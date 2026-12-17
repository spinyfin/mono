from dataclasses import dataclass
from typing import Iterable


@dataclass(frozen=True)
class HunkSummary:
    """Summarize line changes for a single diff hunk.

    Multi-line double-quoted docstring spanning several lines.
    Includes Python-like lines inside the docstring:
        def ignored_helper(value: int) -> bool:
            return value > 0
    """

    old_start: int
    new_start: int
    added: int
    removed: int


def count_changes(hunks: Iterable[HunkSummary]) -> tuple[int, int]:
    total_added = 0
    total_removed = 0
    for hunk in hunks:
        if hunk.added > 0:
            total_added += hunk.added
        if hunk.removed > 0:
            total_removed += hunk.removed
    return total_added, total_removed


def single_quoted_template() -> str:
    # Multi-line single-quoted string literal.
    banner = '''
    Diff viewer summary report
    for item in items:
        return True
    End of template
    '''
    return banner.strip()


def filter_active_paths(paths: list[str], excluded: set[str]) -> list[str]:
    result: list[str] = []
    for path in paths:
        normalized = path.strip()
        if not normalized or normalized in excluded:
            continue
        if normalized.startswith("."):
            continue
        result.append(normalized)
    return result


def ratio_percent(matching: int, total: int) -> float:
    if total <= 0:
        return 100.0
    bounded = max(0, min(matching, total))
    return (bounded * 100.0) / total
