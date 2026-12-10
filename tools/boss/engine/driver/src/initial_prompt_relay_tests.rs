use super::*;
use std::{fs, time::Duration};

#[test]
fn kiro_startup_terminal_replies_pass_before_brief_but_keystrokes_do_not() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(temp.path().join("initial_prompt.py"), LAUNCHER).unwrap();
    let output = std::process::Command::new("python3")
        .args(["-I", "-c", KIRO_STARTUP_REPLAY])
        .arg(temp.path())
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
}

const KIRO_STARTUP_REPLAY: &str = r#"
import importlib.util, pathlib, sys
spec = importlib.util.spec_from_file_location('launcher', pathlib.Path(sys.argv[1]) / 'initial_prompt.py')
launcher = importlib.util.module_from_spec(spec)
spec.loader.exec_module(launcher)
# Kiro 3.8.2 clears the screen, probes cursor/status, enables focus reporting,
# and requests the background color before the integrity handshake completes.
startup = b'\x1b[2J\x1b[6n\x1b[5n\x1b[?1004h\x1b]11;?\x07'
view = launcher.TerminalTail()
view.feed(startup)
assert view.tail() == b''
assert [launcher.REPLIES[q[1]] for q in launcher.QUERIES.finditer(startup)] == [b'\x1b[1;1R', b'\x1b[0n']
replies = b'\x1b[24;80R\x1b[0n\x1b[I\x1b[O\x1b]11;rgb:0000/0000/0000\x07'
for stream in (replies, b'\x1b[3n'):
    for split in range(len(stream) + 1):
        before, pending, refused = launcher.take_terminal_replies(stream[:split], b'')
        assert not refused, (stream, split)
        after, pending, refused = launcher.take_terminal_replies(stream[split:], pending)
        assert not refused and not pending and before + after == stream, (stream, split)
    forwarded, pending = b'', b''
    for byte in stream:
        part, pending, refused = launcher.take_terminal_replies(bytes([byte]), pending)
        assert not refused
        forwarded += part
    assert forwarded == stream and not pending
for index in range(len(replies) + 1):
    assert launcher.take_terminal_replies(replies[:index] + b'x' + replies[index:], b'')[2]
for invalid in (b'\x1b[1n', b'\x1b[4n', b'\x1b[1I', b'\x1b[2J', b'\x1b[A', b'\x1b[?1004h'):
    assert launcher.take_terminal_replies(invalid, b'')[2], invalid
"#;

#[test]
fn relay_forwards_typed_input_while_the_driver_keeps_writing_after_delivery() {
    exercise_queued_output(false);
}

#[test]
fn relay_refuses_input_when_a_menu_is_beyond_four_queued_reads() {
    exercise_queued_output(true);
}

fn exercise_queued_output(menu: bool) {
    let temp = tempfile::tempdir().unwrap();
    provision(temp.path(), temp.path(), "private sentinel", &crate::ClaudeDriver).unwrap();
    let stub = temp.path().join("stub.py");
    fs::write(&stub, STUB).unwrap();
    let wrapper = temp.path().join("wrapper.py");
    fs::write(&wrapper, WRAPPER).unwrap();
    let output = boss_command_runner::output_blocking_timeout_in_group(
        std::process::Command::new("python3")
            .args(["-I", "-c", HARNESS])
            .arg(temp.path())
            .arg(if menu { "menu" } else { "continuous" })
            .stdin(std::process::Stdio::null()),
        Duration::from_secs(40),
        |_| {},
    )
    .unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
}

// Keep the initial finite burst within the PTY's capacity, but split it into
// many reads in the relay. The menu is queued before the harness types keys.
// In continuous mode a separate writer never pauses to wait for user input.
const STUB: &str = r#"
import os, pathlib, sys, tty
root, mode = pathlib.Path(sys.argv[1]), sys.argv[2]
tty.setraw(0)
os.write(1, b'\x1b[?2004hClaude Code')
data = b''
while not data.endswith(b'\x1b[201~'):
    data += os.read(0, 4096)
os.write(1, b'\r\n[Pasted text #1 +1 lines]')
while not data.endswith(b'\r'):
    data += os.read(0, 4096)
payload = b'\r' * 512
if mode == 'menu':
    payload += b'\r\nDo you trust the files in this folder?\r\n > Yes, I trust this folder\r\n   No, exit\r\n'
os.write(1, payload)
(root / 'queued').touch()
if mode == 'continuous' and os.fork() == 0:
    while True:
        os.write(1, b'\r' * 65536)
with (root / 'received').open('wb', buffering=0) as out:
    while True:
        out.write(os.read(0, 4096))
"#;

// Control scheduling and read fragmentation, not the guard: pause after
// delivery until both the output and typed keys are queued. Replenish the
// continuous stream after each small read so every drain decision has output
// available, even on a scheduler that otherwise favors the relay's reader.
const WRAPPER: &str = r#"
import os, pathlib, runpy, select, sys, time
root, mode = pathlib.Path(sys.argv[1]), sys.argv[2]
real_read, real_select, real_write = os.read, select.select, os.write
reads, gated = 0, False
def delivered():
    return (root / 'initial-prompt.delivered').exists()
def controlled_select(r, w, x, timeout=None):
    global gated
    if delivered() and not gated:
        gated = True
        while not (root / 'go').exists():
            time.sleep(0.001)
    return real_select(r, w, x, timeout)
def fragmented_read(fd, size):
    global reads
    if fd != 0 and delivered():
        chunk = real_read(fd, min(size, 64))
        reads += 1
        if mode == 'continuous':
            assert real_select([fd], [], [], 10)[0], 'writer stopped producing output'
        return chunk
    return real_read(fd, size)
def observed_write(fd, data):
    if fd != 1 and b'hello' in data:
        (root / 'forwarded-after-reads').write_text(str(reads))
    return real_write(fd, data)
os.read, os.write, select.select = fragmented_read, observed_write, controlled_select
sys.argv = [str(root / 'initial-prompt.py'), sys.executable, str(root / 'stub.py'), str(root), mode]
runpy.run_path(sys.argv[0], run_name='__main__')
"#;

const HARNESS: &str = r#"
import os, pathlib, pty, select, subprocess, sys, time
root, mode = pathlib.Path(sys.argv[1]), sys.argv[2]
master, slave = pty.openpty()
proc = subprocess.Popen(
    [sys.executable, '-I', str(root / 'wrapper.py'), str(root), mode],
    stdin=slave, stdout=slave, stderr=slave, start_new_session=True,
)
os.close(slave)
typed, captured, deadline = False, b'', time.monotonic() + 20
try:
    while time.monotonic() < deadline:
        if select.select([master], [], [], 0.05)[0]:
            try:
                captured = (captured + os.read(master, 65536))[-4096:]
            except OSError:
                break
        if not typed and (root / 'queued').exists() and (root / 'initial-prompt.delivered').exists():
            os.write(master, b'hello\r')
            (root / 'go').touch()
            typed = True
        received = (root / 'received').read_bytes() if (root / 'received').exists() else b''
        if mode == 'menu':
            assert not received, ('user bytes reached menu', received)
        if mode == 'continuous' and b'hello\r' in received:
            assert int((root / 'forwarded-after-reads').read_text()) > 4, (root / 'forwarded-after-reads').read_text()
            break
        if proc.poll() is not None:
            break
    else:
        raise AssertionError(('relay deadline expired', captured, received))
    assert typed, captured
    if mode == 'menu':
        proc.wait(timeout=5)
        assert proc.returncode == 1, (proc.returncode, captured)
        assert b'input refused' in captured, captured
        assert not received, received
        assert not (root / 'forwarded-after-reads').exists()
    else:
        assert b'hello\r' in received, (received, captured)
finally:
    if proc.poll() is None:
        proc.kill()
    proc.wait(timeout=5)
    os.close(master)
"#;
