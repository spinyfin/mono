// Slims a rustc `-Zself-profile` (`*.mm_profdata`, format v9) inside a build
// action before remote upload.
//
// Usage:
//   slim_self_profile <raw_dir> <out_dir>
//
// Keeps every interval event (so query counts, self time, total time, and
// caller chains stay exact) and drops `QueryCacheHitCount` events. Query keys
// (`\x1e<key>`) are kept only for the target queries listed in
// `RUSTC_SELF_PROFILE_KEEP_ARGS` (comma-separated; default:
// `evaluate_obligation`) and for the enclosing query frames on the thread
// stack whenever a target query runs. Every other event is rewritten to its
// label-only string id.
//
// Output strings are flattened (no recursive `0xFE` references) and capped so
// even a multi-gigabyte `args` profile fits comfortably under remote-cache
// output size limits while remaining readable by `summarize_self_profile.py`.
//
// Built as a `cc_binary` rather than a `rust_binary` so passing it through
// `--@rules_rust//rust/settings:zself_profile_filter` cannot create a
// dependency cycle through `_zself_profile_filter` on Rust rules.

#include <dirent.h>
#include <fcntl.h>
#include <sys/stat.h>
#include <unistd.h>

#include <algorithm>
#include <chrono>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <iostream>
#include <sstream>
#include <string>
#include <unordered_map>
#include <unordered_set>
#include <utility>
#include <vector>

namespace {

constexpr uint32_t kFormatVersion = 9;
constexpr uint8_t kPageEvents = 0;
constexpr uint8_t kPageStringData = 1;
constexpr uint8_t kPageStringIndex = 2;
constexpr size_t kHeaderSize = 8;
constexpr size_t kEventSize = 32;
constexpr size_t kPageWriteChunk = 4 * 1024 * 1024;
constexpr size_t kEventChunk = 4 * 1024 * 1024;

constexpr uint64_t kMetadataStringId = 100'000'001;
constexpr uint64_t kFirstRegularStringId = kMetadataStringId + 2;
constexpr uint8_t kStringTerminator = 0xFF;
constexpr uint8_t kStringRefTag = 0xFE;
constexpr uint8_t kArgSeparator = 0x1E;
constexpr uint64_t kIntegerMarker = 0xFFFF'FFFF'FFFFULL - 1;

constexpr size_t kMaxLabelBytes = 300;
constexpr size_t kMaxAncestorKeyBytes = 400;
constexpr size_t kMaxTargetKeyBytes = 4096;
constexpr size_t kMaxTargetReadBytes = 65536;
constexpr uint64_t kDefaultMaxStringBytes = 200ULL * 1024 * 1024;

inline uint32_t read_u32_le(const uint8_t* p) {
  return uint32_t(p[0]) | (uint32_t(p[1]) << 8) | (uint32_t(p[2]) << 16) |
         (uint32_t(p[3]) << 24);
}

inline uint64_t read_u64_le(const uint8_t* p) {
  return uint64_t(read_u32_le(p)) | (uint64_t(read_u32_le(p + 4)) << 32);
}

inline void append_u32_le(std::vector<uint8_t>& out, uint32_t v) {
  out.push_back(uint8_t(v & 0xFF));
  out.push_back(uint8_t((v >> 8) & 0xFF));
  out.push_back(uint8_t((v >> 16) & 0xFF));
  out.push_back(uint8_t((v >> 24) & 0xFF));
}

inline void append_u64_le(std::vector<uint8_t>& out, uint64_t v) {
  append_u32_le(out, uint32_t(v & 0xFFFF'FFFFULL));
  append_u32_le(out, uint32_t(v >> 32));
}

bool pread_exact(int fd, uint8_t* buf, size_t n, uint64_t off) {
  size_t done = 0;
  while (done < n) {
    ssize_t r = pread(fd, buf + done, n - done, static_cast<off_t>(off + done));
    if (r <= 0) return false;
    done += size_t(r);
  }
  return true;
}

bool write_all(int fd, const uint8_t* buf, size_t n) {
  size_t done = 0;
  while (done < n) {
    ssize_t w = write(fd, buf + done, n - done);
    if (w <= 0) return false;
    done += size_t(w);
  }
  return true;
}

struct PageSpan {
  uint64_t file_offset;
  uint64_t logical_start;
  uint64_t len;
};

struct StreamReader {
  int fd = -1;
  std::vector<PageSpan> pages;
  uint64_t total_len = 0;

  size_t read_at(uint64_t logical_pos, uint8_t* buf, size_t len) const {
    if (logical_pos >= total_len || len == 0) return 0;
    auto it = std::upper_bound(
        pages.begin(), pages.end(), logical_pos,
        [](uint64_t val, const PageSpan& p) { return val < p.logical_start; });
    size_t idx = (it == pages.begin()) ? 0 : size_t((it - pages.begin()) - 1);
    size_t written = 0;
    while (written < len && idx < pages.size()) {
      const PageSpan& p = pages[idx];
      if (logical_pos < p.logical_start || logical_pos >= p.logical_start + p.len) {
        ++idx;
        continue;
      }
      uint64_t off_in_page = logical_pos - p.logical_start;
      size_t want = std::min(len - written, size_t(p.len - off_in_page));
      if (!pread_exact(fd, buf + written, want, p.file_offset + off_in_page)) {
        break;
      }
      written += want;
      logical_pos += want;
      ++idx;
    }
    return written;
  }

  std::vector<uint8_t> read_all() const {
    std::vector<uint8_t> out(static_cast<size_t>(total_len));
    size_t pos = 0;
    while (pos < out.size()) {
      size_t n = read_at(pos, out.data() + pos, out.size() - pos);
      if (n == 0) break;
      pos += n;
    }
    out.resize(pos);
    return out;
  }
};

struct StringTable {
  StreamReader data;
  std::unordered_map<uint64_t, uint64_t> index;
  std::unordered_map<uint64_t, std::string> ref_cache;

  bool init(const StreamReader& index_reader) {
    std::vector<uint8_t> raw = index_reader.read_all();
    if (raw.size() < kHeaderSize || std::memcmp(raw.data(), "MMSI", 4) != 0) {
      std::cerr << "slim_self_profile: bad MMSI header\n";
      return false;
    }
    for (size_t off = kHeaderSize; off + 16 <= raw.size(); off += 16) {
      uint64_t id = read_u64_le(raw.data() + off);
      uint64_t pos = read_u64_le(raw.data() + off + 8);
      index[id] = pos;
    }
    return true;
  }

  bool logical_pos(uint64_t id, uint64_t* out) const {
    if (id <= kMetadataStringId) {
      auto it = index.find(id);
      if (it == index.end()) return false;
      *out = it->second;
      return true;
    }
    if (id < kFirstRegularStringId) return false;
    *out = id - kFirstRegularStringId;
    return true;
  }

  bool read_bytes(uint64_t id, size_t limit, bool stop_at_sep, int depth,
                  std::string& out) {
    if (depth > 64) return true;
    auto cit = ref_cache.find(id);
    if (cit != ref_cache.end()) {
      for (char ch : cit->second) {
        uint8_t b = uint8_t(ch);
        if (stop_at_sep && b == kArgSeparator) return true;
        if (out.size() >= limit) return true;
        out.push_back(ch);
      }
      return false;
    }
    uint64_t pos = 0;
    if (!logical_pos(id, &pos)) {
      const char* fb = "<unknown>";
      size_t take = std::min(std::strlen(fb), limit > out.size() ? limit - out.size() : 0);
      out.append(fb, take);
      return false;
    }
    uint8_t buf[4096];
    const size_t chunk_len = stop_at_sep ? 256 : sizeof(buf);
    const bool can_cache = depth > 0 && !stop_at_sep;
    bool complete = true;
    std::string piece;
    while (out.size() < limit) {
      size_t n = data.read_at(pos, buf, chunk_len);
      if (n == 0) break;
      bool jumped = false;
      for (size_t i = 0; i < n; ++i) {
        uint8_t b = buf[i];
        if (b == kStringTerminator) {
          if (can_cache && complete && piece.size() <= 200) {
            ref_cache.emplace(id, std::move(piece));
          }
          return false;
        }
        if (stop_at_sep && b == kArgSeparator) return true;
        if (b == kStringRefTag) {
          uint8_t rb[8];
          if (data.read_at(pos + i + 1, rb, 8) != 8) return true;
          uint64_t ref_id = read_u64_le(rb);
          if (read_bytes(ref_id, limit, stop_at_sep, depth + 1, out)) return true;
          complete = false;
          pos += i + 9;
          jumped = true;
          break;
        }
        if (out.size() >= limit) return true;
        out.push_back(static_cast<char>(b));
        if (can_cache && piece.size() <= 201) {
          piece.push_back(static_cast<char>(b));
        }
      }
      if (!jumped) pos += n;
    }
    return out.size() >= limit;
  }

  std::string read_label(uint64_t id, size_t limit = kMaxLabelBytes) {
    std::string out;
    out.reserve(64);
    read_bytes(id, limit, true, 0, out);
    return out;
  }

  std::string read_full(uint64_t id, size_t limit) {
    std::string out;
    out.reserve(std::min<size_t>(limit, 512));
    read_bytes(id, limit, false, 0, out);
    return out;
  }
};

struct Event {
  uint64_t kind_id;
  uint64_t event_id;
  uint32_t thread;
  uint32_t low1;
  uint32_t low2;
  uint32_t upper;

  static Event decode(const uint8_t* p) {
    return Event{
        read_u64_le(p + 0),
        read_u64_le(p + 8),
        read_u32_le(p + 16),
        read_u32_le(p + 20),
        read_u32_le(p + 24),
        read_u32_le(p + 28),
    };
  }

  void encode(std::vector<uint8_t>& out) const {
    append_u64_le(out, kind_id);
    append_u64_le(out, event_id);
    append_u32_le(out, thread);
    append_u32_le(out, low1);
    append_u32_le(out, low2);
    append_u32_le(out, upper);
  }

  uint64_t start() const {
    return uint64_t(low1) | (uint64_t(upper & 0xFFFF'0000U) << 16);
  }

  uint64_t end() const {
    return uint64_t(low2) | (uint64_t(upper & 0x0000'FFFFU) << 32);
  }
};

struct StackFrame {
  uint64_t start;
  uint64_t event_id;
  uint64_t duration;
  uint64_t child_ns;
  bool is_target;
  bool marked_ancestor;
};

struct LabelCache {
  std::vector<std::string> names;
  std::unordered_map<std::string, uint32_t> to_idx;
  std::vector<bool> is_target;
  std::unordered_map<uint64_t, uint32_t> event_idx;

  uint32_t get(uint64_t eid, StringTable& strings,
               const std::unordered_set<std::string>& keep_labels) {
    auto it = event_idx.find(eid);
    if (it != event_idx.end()) return it->second;
    std::string name = strings.read_label(eid);
    auto nit = to_idx.find(name);
    uint32_t idx = 0;
    if (nit != to_idx.end()) {
      idx = nit->second;
    } else {
      idx = uint32_t(names.size());
      bool target = keep_labels.count(name) > 0;
      names.push_back(name);
      to_idx.emplace(name, idx);
      is_target.push_back(target);
    }
    event_idx.emplace(eid, idx);
    return idx;
  }
};

struct OutputStrings {
  std::vector<uint8_t> buf;
  std::unordered_map<std::string, uint64_t> ids;
  std::unordered_map<uint32_t, uint64_t> label_ids;
  uint64_t metadata_offset = 0;

  explicit OutputStrings(const std::string& metadata) {
    buf.reserve(8 * 1024 * 1024);
    buf.insert(buf.end(), {'M', 'M', 'S', 'D'});
    append_u32_le(buf, kFormatVersion);
    metadata_offset = buf.size();
    for (unsigned char c : metadata) {
      buf.push_back((c == kStringTerminator || c == kStringRefTag) ? '?' : c);
    }
    buf.push_back(kStringTerminator);
  }

  uint64_t intern(const std::string& text) {
    auto it = ids.find(text);
    if (it != ids.end()) return it->second;
    uint64_t id = uint64_t(buf.size()) + kFirstRegularStringId;
    for (unsigned char c : text) {
      buf.push_back((c == kStringTerminator || c == kStringRefTag) ? '?' : c);
    }
    buf.push_back(kStringTerminator);
    ids.emplace(text, id);
    return id;
  }

  uint64_t intern_label(uint32_t lidx, const std::string& label) {
    auto it = label_ids.find(lidx);
    if (it != label_ids.end()) return it->second;
    uint64_t id = intern(label);
    label_ids.emplace(lidx, id);
    return id;
  }
};

bool write_pages(int fd, uint8_t tag, const uint8_t* data, size_t len) {
  size_t off = 0;
  while (off < len) {
    size_t chunk = std::min(len - off, kPageWriteChunk);
    uint8_t hdr[5];
    hdr[0] = tag;
    hdr[1] = uint8_t(chunk & 0xFF);
    hdr[2] = uint8_t((chunk >> 8) & 0xFF);
    hdr[3] = uint8_t((chunk >> 16) & 0xFF);
    hdr[4] = uint8_t((chunk >> 24) & 0xFF);
    if (!write_all(fd, hdr, sizeof(hdr))) return false;
    if (!write_all(fd, data + off, chunk)) return false;
    off += chunk;
  }
  return true;
}

std::string compact_obligation_key(const std::string& key, size_t max_bytes) {
  if (key.size() <= max_bytes) return key;
  const std::string marker = "] }, value: Binder { value: ";
  size_t mpos = key.find(marker);
  if (mpos != std::string::npos) {
    size_t tail_avail = key.size() - mpos;
    size_t tail_keep = std::min(tail_avail, (max_bytes * 2) / 3);
    size_t head_keep = max_bytes > tail_keep ? max_bytes - tail_keep : 0;
    head_keep = std::min(head_keep, mpos);
    return key.substr(0, head_keep) + key.substr(mpos, tail_keep);
  }
  return key.substr(0, max_bytes);
}

bool scan_layout(int fd, uint64_t file_len, StreamReader& events,
                 StreamReader& string_data, StreamReader& string_index) {
  uint8_t header[kHeaderSize];
  if (file_len < kHeaderSize || !pread_exact(fd, header, kHeaderSize, 0) ||
      std::memcmp(header, "MMPD", 4) != 0) {
    std::cerr << "slim_self_profile: not an MMPD profile\n";
    return false;
  }
  uint32_t ver = read_u32_le(header + 4);
  if (ver != kFormatVersion) {
    std::cerr << "slim_self_profile: unsupported format version " << ver << "\n";
    return false;
  }
  events.fd = string_data.fd = string_index.fd = fd;
  uint64_t pos = kHeaderSize;
  uint8_t ph[5];
  while (pos < file_len) {
    if (pos + 5 > file_len || !pread_exact(fd, ph, 5, pos)) {
      std::cerr << "slim_self_profile: truncated page header\n";
      return false;
    }
    uint8_t tag = ph[0];
    uint64_t size = read_u32_le(ph + 1);
    if (size == 0 || pos + 5 + size > file_len) {
      std::cerr << "slim_self_profile: corrupt page header\n";
      return false;
    }
    uint64_t data_off = pos + 5;
    StreamReader* dst = nullptr;
    if (tag == kPageEvents) dst = &events;
    else if (tag == kPageStringData) dst = &string_data;
    else if (tag == kPageStringIndex) dst = &string_index;
    else {
      std::cerr << "slim_self_profile: unknown page tag " << int(tag) << "\n";
      return false;
    }
    dst->pages.push_back(PageSpan{data_off, dst->total_len, size});
    dst->total_len += size;
    pos = data_off + size;
  }
  return !events.pages.empty() && !string_data.pages.empty() &&
         !string_index.pages.empty();
}

struct KindInfo {
  bool is_cache_hit;
  bool is_int_kept;
  std::string name;
};

bool process_profile(const std::string& input_path,
                     const std::string& output_path,
                     const std::string& stats_path,
                     const std::unordered_set<std::string>& keep_labels,
                     uint64_t max_string_bytes) {
  auto t0 = std::chrono::steady_clock::now();
  struct stat st {};
  if (stat(input_path.c_str(), &st) != 0) {
    std::cerr << "slim_self_profile: cannot stat " << input_path << "\n";
    return false;
  }
  uint64_t input_size = uint64_t(st.st_size);
  int fd = open(input_path.c_str(), O_RDONLY);
  if (fd < 0) {
    std::cerr << "slim_self_profile: cannot open " << input_path << "\n";
    return false;
  }

  StreamReader ev_reader, sd_reader, si_reader;
  if (!scan_layout(fd, input_size, ev_reader, sd_reader, si_reader)) {
    close(fd);
    return false;
  }
  StringTable strings{sd_reader, {}, {}};
  if (!strings.init(si_reader)) {
    close(fd);
    return false;
  }
  std::string metadata = strings.read_full(kMetadataStringId, 1 << 20);

  LabelCache labels;
  std::unordered_map<uint64_t, KindInfo> kind_cache;
  std::unordered_map<uint32_t, std::vector<StackFrame>> stacks;
  std::unordered_map<uint64_t, uint64_t> target_self_ns;
  std::unordered_set<uint64_t> ancestor_ids;
  uint64_t total_events = 0;
  uint64_t dropped_cache_hits = 0;

  // Pass 1: reverse walk to identify target event ids and their ancestors.
  std::vector<uint8_t> read_buf(kEventChunk);
  std::vector<uint8_t> tail_carry;
  std::vector<uint8_t> combined;
  uint64_t ev_end = ev_reader.total_len;
  while (ev_end > kHeaderSize) {
    uint64_t start = ev_end > kEventChunk ? ev_end - kEventChunk : kHeaderSize;
    if (start < kHeaderSize) start = kHeaderSize;
    size_t len = size_t(ev_end - start);
    ev_reader.read_at(start, read_buf.data(), len);
    ev_end = start;

    combined.clear();
    combined.insert(combined.end(), read_buf.begin(), read_buf.begin() + len);
    combined.insert(combined.end(), tail_carry.begin(), tail_carry.end());
    tail_carry.clear();

    size_t rem = combined.size() % kEventSize;
    size_t start_off = 0;
    if (rem != 0 && ev_end > kHeaderSize) {
      tail_carry.insert(tail_carry.end(), combined.begin(),
                        combined.begin() + rem);
      start_off = rem;
    }
    for (size_t off = combined.size(); off >= start_off + kEventSize;
         off -= kEventSize) {
      Event ev = Event::decode(combined.data() + (off - kEventSize));
      ++total_events;

      auto kit = kind_cache.find(ev.kind_id);
      if (kit == kind_cache.end()) {
        std::string name = strings.read_label(ev.kind_id, 64);
        KindInfo info{name == "QueryCacheHitCount", name == "ArtifactSize",
                      std::move(name)};
        kit = kind_cache.emplace(ev.kind_id, std::move(info)).first;
      }
      if (kit->second.is_cache_hit) {
        ++dropped_cache_hits;
        continue;
      }
      uint64_t end = ev.end();
      if (end >= kIntegerMarker) continue;
      uint64_t ev_start = ev.start();
      if (end < ev_start) continue;

      uint32_t lidx = labels.get(ev.event_id, strings, keep_labels);
      bool is_target = labels.is_target[lidx];
      uint64_t duration = end - ev_start;

      auto& stack = stacks[ev.thread];
      while (!stack.empty() && stack.back().start > ev_start) {
        StackFrame popped = stack.back();
        stack.pop_back();
        if (popped.is_target) {
          uint64_t self_ns = popped.duration > popped.child_ns
                                 ? popped.duration - popped.child_ns
                                 : 0;
          target_self_ns[popped.event_id] += self_ns;
        }
      }
      if (!stack.empty()) {
        stack.back().child_ns += duration;
      }
      if (is_target) {
        for (auto it = stack.rbegin(); it != stack.rend(); ++it) {
          if (it->marked_ancestor) break;
          it->marked_ancestor = true;
          ancestor_ids.insert(it->event_id);
        }
      }
      stack.push_back(
          StackFrame{ev_start, ev.event_id, duration, 0, is_target, false});
    }
  }
  for (auto& kv : stacks) {
    for (const auto& frame : kv.second) {
      if (frame.is_target) {
        uint64_t self_ns = frame.duration > frame.child_ns
                               ? frame.duration - frame.child_ns
                               : 0;
        target_self_ns[frame.event_id] += self_ns;
      }
    }
  }

  OutputStrings out_strings(metadata);
  std::unordered_map<uint64_t, uint64_t> new_kind_ids;
  for (const auto& kv : kind_cache) {
    new_kind_ids[kv.first] = out_strings.intern(kv.second.name);
  }

  std::unordered_map<uint64_t, uint64_t> kept_event_map;
  uint64_t kept_ancestors = 0;
  uint64_t dropped_ancestors = 0;
  for (uint64_t eid : ancestor_ids) {
    auto lit = labels.event_idx.find(eid);
    if (lit == labels.event_idx.end()) continue;
    uint32_t lidx = lit->second;
    if (labels.is_target[lidx]) continue;
    if (out_strings.buf.size() >= max_string_bytes / 2) {
      ++dropped_ancestors;
      continue;
    }
    const std::string& label = labels.names[lidx];
    std::string full =
        strings.read_full(eid, label.size() + 1 + kMaxAncestorKeyBytes);
    size_t sep = full.find(static_cast<char>(kArgSeparator));
    if (sep != std::string::npos) {
      std::string trimmed = full.substr(sep + 1, kMaxAncestorKeyBytes);
      std::string formatted =
          label + static_cast<char>(kArgSeparator) + trimmed;
      kept_event_map[eid] = out_strings.intern(formatted);
      ++kept_ancestors;
    }
  }

  std::vector<std::pair<uint64_t, uint64_t>> ranked(target_self_ns.begin(),
                                                    target_self_ns.end());
  std::sort(ranked.begin(), ranked.end(),
            [](const auto& a, const auto& b) { return a.second > b.second; });

  uint64_t kept_targets = 0;
  uint64_t dropped_targets = 0;
  for (const auto& kv : ranked) {
    uint64_t eid = kv.first;
    if (kept_event_map.count(eid)) {
      ++kept_targets;
      continue;
    }
    if (out_strings.buf.size() >= max_string_bytes) {
      ++dropped_targets;
      continue;
    }
    auto lit = labels.event_idx.find(eid);
    if (lit == labels.event_idx.end()) continue;
    const std::string& label = labels.names[lit->second];
    std::string full =
        strings.read_full(eid, label.size() + 1 + kMaxTargetReadBytes);
    size_t sep = full.find(static_cast<char>(kArgSeparator));
    if (sep != std::string::npos) {
      std::string compact =
          compact_obligation_key(full.substr(sep + 1), kMaxTargetKeyBytes);
      std::string formatted =
          label + static_cast<char>(kArgSeparator) + compact;
      kept_event_map[eid] = out_strings.intern(formatted);
      ++kept_targets;
    }
  }

  // Pass 2: stream events forward into the slim MMPD file.
  int out_fd =
      open(output_path.c_str(), O_WRONLY | O_CREAT | O_TRUNC, 0644);
  if (out_fd < 0) {
    std::cerr << "slim_self_profile: cannot create " << output_path << "\n";
    close(fd);
    return false;
  }
  std::vector<uint8_t> mmpd_hdr{'M', 'M', 'P', 'D'};
  append_u32_le(mmpd_hdr, kFormatVersion);
  bool ok = write_all(out_fd, mmpd_hdr.data(), mmpd_hdr.size());

  std::vector<uint8_t> ev_out;
  ev_out.reserve(kPageWriteChunk + kEventSize);
  ev_out.insert(ev_out.end(), {'M', 'M', 'E', 'S'});
  append_u32_le(ev_out, kFormatVersion);

  std::vector<uint8_t> carry;
  uint64_t ev_pos = kHeaderSize;
  uint64_t kept_events = 0;
  while (ok && ev_pos < ev_reader.total_len) {
    size_t len = std::min<uint64_t>(ev_reader.total_len - ev_pos, kEventChunk);
    ev_reader.read_at(ev_pos, read_buf.data(), len);
    ev_pos += len;

    const uint8_t* ptr = read_buf.data();
    size_t total = len;
    if (!carry.empty()) {
      carry.insert(carry.end(), read_buf.begin(), read_buf.begin() + len);
      ptr = carry.data();
      total = carry.size();
    }
    size_t usable = (total / kEventSize) * kEventSize;
    for (size_t off = 0; off < usable; off += kEventSize) {
      Event ev = Event::decode(ptr + off);
      auto kit = kind_cache.find(ev.kind_id);
      if (kit == kind_cache.end() || kit->second.is_cache_hit) continue;
      if (ev.end() >= kIntegerMarker && !kit->second.is_int_kept) continue;
      ev.kind_id = new_kind_ids[ev.kind_id];
      auto kept_it = kept_event_map.find(ev.event_id);
      if (kept_it != kept_event_map.end()) {
        ev.event_id = kept_it->second;
      } else {
        uint32_t lidx = labels.get(ev.event_id, strings, keep_labels);
        ev.event_id = out_strings.intern_label(lidx, labels.names[lidx]);
      }
      ev.encode(ev_out);
      ++kept_events;
      if (ev_out.size() >= kPageWriteChunk) {
        ok = write_pages(out_fd, kPageEvents, ev_out.data(), ev_out.size());
        ev_out.clear();
        if (!ok) break;
      }
    }
    carry.assign(ptr + usable, ptr + total);
  }
  if (ok && !ev_out.empty()) {
    ok = write_pages(out_fd, kPageEvents, ev_out.data(), ev_out.size());
  }
  if (ok) {
    ok = write_pages(out_fd, kPageStringData, out_strings.buf.data(),
                     out_strings.buf.size());
  }
  std::vector<uint8_t> idx_buf{'M', 'M', 'S', 'I'};
  append_u32_le(idx_buf, kFormatVersion);
  append_u64_le(idx_buf, kMetadataStringId);
  append_u64_le(idx_buf, out_strings.metadata_offset);
  if (ok) {
    ok = write_pages(out_fd, kPageStringIndex, idx_buf.data(), idx_buf.size());
  }
  close(out_fd);
  close(fd);
  if (!ok) {
    std::cerr << "slim_self_profile: write failed for " << output_path << "\n";
    return false;
  }

  struct stat out_st {};
  uint64_t output_size = (stat(output_path.c_str(), &out_st) == 0)
                             ? uint64_t(out_st.st_size)
                             : 0;
  auto elapsed_ms = std::chrono::duration_cast<std::chrono::milliseconds>(
                        std::chrono::steady_clock::now() - t0)
                        .count();

  std::ostringstream stats;
  stats << "input_bytes: " << input_size << "\n"
        << "output_bytes: " << output_size << "\n"
        << "string_data_bytes: " << out_strings.buf.size() << "\n"
        << "total_events: " << total_events << "\n"
        << "kept_events: " << kept_events << "\n"
        << "dropped_cache_hits: " << dropped_cache_hits << "\n"
        << "kept_ancestor_keys: " << kept_ancestors << "\n"
        << "dropped_ancestor_keys: " << dropped_ancestors << "\n"
        << "kept_target_keys: " << kept_targets << "\n"
        << "dropped_target_keys: " << dropped_targets << "\n"
        << "elapsed_ms: " << elapsed_ms << "\n";
  std::string stats_text = stats.str();
  int sfd = open(stats_path.c_str(), O_WRONLY | O_CREAT | O_TRUNC, 0644);
  if (sfd >= 0) {
    write_all(sfd, reinterpret_cast<const uint8_t*>(stats_text.data()),
              stats_text.size());
    close(sfd);
  }
  std::cerr << stats_text;
  return true;
}

std::unordered_set<std::string> parse_keep_labels() {
  const char* env = std::getenv("RUSTC_SELF_PROFILE_KEEP_ARGS");
  std::string raw = env ? env : "evaluate_obligation";
  std::unordered_set<std::string> out;
  std::stringstream ss(raw);
  std::string item;
  while (std::getline(ss, item, ',')) {
    while (!item.empty() && std::isspace(static_cast<unsigned char>(item.front()))) {
      item.erase(item.begin());
    }
    while (!item.empty() && std::isspace(static_cast<unsigned char>(item.back()))) {
      item.pop_back();
    }
    if (!item.empty()) out.insert(std::move(item));
  }
  return out;
}

}  // namespace

int main(int argc, char** argv) {
  if (argc != 3) {
    std::cerr << "usage: " << argv[0] << " <raw_dir> <out_dir>\n";
    return 2;
  }
  std::string raw_dir = argv[1];
  std::string out_dir = argv[2];
  mkdir(out_dir.c_str(), 0755);

  auto keep_labels = parse_keep_labels();
  uint64_t max_string_bytes = kDefaultMaxStringBytes;
  if (const char* env = std::getenv("RUSTC_SELF_PROFILE_MAX_STRING_BYTES")) {
    char* end = nullptr;
    unsigned long long v = std::strtoull(env, &end, 10);
    if (end && *end == '\0' && v > 0) max_string_bytes = uint64_t(v);
  }

  DIR* dir = opendir(raw_dir.c_str());
  if (!dir) {
    std::cerr << "slim_self_profile: cannot open " << raw_dir << "\n";
    return 1;
  }
  size_t found = 0;
  while (struct dirent* ent = readdir(dir)) {
    std::string name = ent->d_name;
    const std::string ext = ".mm_profdata";
    if (name.size() <= ext.size() ||
        name.compare(name.size() - ext.size(), ext.size(), ext) != 0) {
      continue;
    }
    std::string stem = name.substr(0, name.size() - ext.size());
    std::string in_path = raw_dir + "/" + name;
    std::string out_path = out_dir + "/" + name;
    std::string stats_path = out_dir + "/" + stem + ".filter_stats.txt";
    if (!process_profile(in_path, out_path, stats_path, keep_labels,
                         max_string_bytes)) {
      closedir(dir);
      return 1;
    }
    ++found;
  }
  closedir(dir);
  if (found == 0) {
    std::cerr << "slim_self_profile: no .mm_profdata files in " << raw_dir
              << "\n";
    return 1;
  }
  return 0;
}
