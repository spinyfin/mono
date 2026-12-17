export interface DiffHeaderProps {
  readonly path: string;
  readonly additions: number;
  readonly deletions: number;
  readonly collapsed: boolean;
}

/*
 * Multi-line block comment inside a TSX component module.
 * Mentions JSX-like tags and keywords to verify suppression:
 * <div className="ignored">const x = 1;</div>
 */

export function DiffHeaderBadge(props: DiffHeaderProps) {
  const total = props.additions + props.deletions;
  const statusLabel = props.collapsed ? "Expand" : "Collapse";

  return (
    <header className="diff-header">
      <span className="diff-path">{props.path}</span>
      <span className="diff-added">+{props.additions}</span>
      <span className="diff-removed">-{props.deletions}</span>
      <button type="button" data-total={total}>
        {statusLabel}
      </button>
    </header>
  );
}

// Multi-line template literal used for accessible summary text.
export function buildAriaDescription(props: DiffHeaderProps): string {
  const text = `
    File ${props.path}
    Additions: ${props.additions}
    Deletions: ${props.deletions}
    State: ${props.collapsed ? "collapsed" : "expanded"}
  `;
  return text.trim();
}

export function EmptyDiffNotice(message: string) {
  const fallback = message || "No changes to display";
  return (
    <section className="diff-empty">
      <p className="diff-empty-text">{fallback}</p>
    </section>
  );
}
