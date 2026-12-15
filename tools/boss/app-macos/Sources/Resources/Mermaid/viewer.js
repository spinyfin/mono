/* Only bundled scripts run here; document source arrives as a JS argument. */
const viewport = document.getElementById("viewport");
const diagram = document.getElementById("diagram");
let generation = 0;
let revision = "";
let naturalWidth = 0;
let naturalHeight = 0;
let zoom = 1;
let lastViewportWidth = 0;

function report(error = "") {
  window.webkit.messageHandlers.diagram.postMessage({
    revision,
    error,
    height: Math.ceil(viewport.getBoundingClientRect().height),
    overflowY: viewport.scrollHeight > viewport.clientHeight + 1,
  });
}

function resize() {
  const svg = diagram.querySelector("svg");
  if (!svg || !naturalWidth) return;
  const viewportWidth = viewport.clientWidth;
  lastViewportWidth = viewportWidth;
  // Resolve against the diagram container in CSS, where classic scrollbar
  // gutters and native viewport changes are accounted for in the same layout.
  // A pixel width fitted in ResizeObserver can remain stale in an offscreen web view.
  const heightFitWidth = (584 * naturalWidth) / naturalHeight;
  svg.style.width = `calc(min(100%, ${naturalWidth}px, ${heightFitWidth}px) * ${zoom})`;
  svg.style.height = "auto";
  svg.style.aspectRatio = `${naturalWidth} / ${naturalHeight}`;
  report();
}

window.zoomDiagram = (value) => {
  zoom = value;
  resize();
  viewport.scrollTo(0, 0);
};
new ResizeObserver(() => {
  if (viewport.clientWidth === lastViewportWidth) return;
  resize();
}).observe(viewport);
new ResizeObserver(() => {
  if (naturalWidth && diagram.querySelector("svg")) report();
}).observe(diagram);

window.renderDiagram = async (source, dark, request) => {
  const current = ++generation;
  revision = request;
  naturalWidth = 0;
  diagram.replaceChildren();
  try {
    mermaid.initialize({
      startOnLoad: false,
      securityLevel: "strict",
      suppressErrorRendering: true,
      theme: dark ? "dark" : "default",
      fontFamily: "-apple-system, sans-serif",
      // Document directives must not override the app's appearance or trust policy.
      secure: [
        "secure",
        "securityLevel",
        "startOnLoad",
        "maxTextSize",
        "maxEdges",
        "suppressErrorRendering",
        "theme",
        "themeVariables",
        "themeCSS",
      ],
    });
    const { svg } = await mermaid.render(`diagram-${current}`, source);
    if (current !== generation) return;
    diagram.innerHTML = svg;
    const bounds = diagram.querySelector("svg").viewBox.baseVal;
    if (!(bounds.width > 0 && bounds.height > 0)) throw new Error("Empty diagram");
    naturalWidth = bounds.width;
    naturalHeight = bounds.height;
    resize();
  } catch {
    if (current !== generation) return;
    naturalWidth = 0;
    naturalHeight = 0;
    diagram.replaceChildren();
    report("Could not render this Mermaid diagram. Check its syntax.");
  }
};

// Use the same scrolling path for DOM wheel events and AppKit responder forwarding.
// Send only the unconsumed vertical distance to the surrounding document.
window.scrollDiagram = (dx, dy) => {
  const before = viewport.scrollTop;
  viewport.scrollLeft += dx;
  viewport.scrollTop += dy;
  const remainder = dy - (viewport.scrollTop - before);
  if (Math.abs(dy) >= Math.abs(dx) && Math.abs(remainder) > 0.5) {
    window.webkit.messageHandlers.diagram.postMessage({ revision, scrollY: remainder });
  }
};
viewport.addEventListener(
  "wheel",
  (event) => {
    event.preventDefault();
    const unit = event.deltaMode === 1 ? 16 : event.deltaMode === 2 ? viewport.clientHeight : 1;
    window.scrollDiagram(event.deltaX * unit, event.deltaY * unit);
  },
  { passive: false },
);
