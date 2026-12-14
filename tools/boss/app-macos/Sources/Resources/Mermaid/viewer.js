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
  const width = Math.min(naturalWidth, Math.max(1, viewportWidth - 16)) * zoom;
  svg.style.width = `${width}px`;
  svg.style.height = `${(width * naturalHeight) / naturalWidth}px`;
  report();
}

window.zoomDiagram = (value) => {
  zoom = value;
  resize();
};
new ResizeObserver(() => {
  if (viewport.clientWidth === lastViewportWidth) return;
  resize();
}).observe(viewport);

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
    naturalWidth = bounds.width;
    naturalHeight = bounds.height;
    if (!(naturalWidth > 0 && naturalHeight > 0)) throw new Error("Empty diagram");
    resize();
  } catch {
    if (current !== generation) return;
    diagram.replaceChildren();
    report("Could not render this Mermaid diagram. Check its syntax.");
  }
};
