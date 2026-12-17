export interface DiffSummary {
  readonly fileCount: number;
  readonly addedLines: number;
  readonly removedLines: number;
  readonly label: string;
}

/**
 * Multi-line JSDoc block comment spanning several lines.
 * Includes code-like examples so hunk-only highlighting can be verified
 * when a hunk begins inside the comment and crosses the closing delimiter.
 *
 * export function notExecuted(count: number): boolean {
 *   return count > 0;
 * }
 */

export type DiffMode = "unified" | "side-by-side";

export class DiffStatsTracker {
  private added = 0;
  private removed = 0;
  private files = 0;

  public recordFile(addedLines: number, removedLines: number): void {
    this.files += 1;
    this.added += addedLines;
    this.removed += removedLines;
  }

  public snapshot(label: string): DiffSummary {
    return {
      fileCount: this.files,
      addedLines: this.added,
      removedLines: this.removed,
      label,
    };
  }
}

// Template literal spanning multiple lines with interpolation.
export function formatReport(summary: DiffSummary, mode: DiffMode): string {
  const report = `
    Diff report for ${summary.label}
    Mode: ${mode}
    Files changed: ${summary.fileCount}
    Lines added: ${summary.addedLines}
    Lines removed: ${summary.removedLines}
  `;
  return report.trim();
}

/*
 * Secondary block comment before helper functions.
 * Keeps multiple comment boundaries inside the same fixture.
 */

export function clampPercentage(value: number): number {
  const minimum = 0;
  const maximum = 100;
  if (value < minimum) {
    return minimum;
  }
  if (value > maximum) {
    return maximum;
  }
  return value;
}

export function isSignificantChange(added: number, removed: number): boolean {
  const total = added + removed;
  return total >= 10 && added !== removed;
}
