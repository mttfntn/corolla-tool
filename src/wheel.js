// Draws what the Rust core tells it to. Hit-testing and positions live in Rust
// (wheel.rs), because the webview gets no pointer events during an OS file drag.
const { listen } = window.__TAURI__.event;
const { invoke } = window.__TAURI__.core;

const body = document.body;
const disc = document.getElementById("disc");
const lines = document.getElementById("lines");
const circles = document.getElementById("circles");
const top_ = document.getElementById("top");
const second = document.getElementById("second");
const mark = document.getElementById("mark");
const panel = document.getElementById("panel");
const panelTitle = document.getElementById("panel-title");
const panelRows = document.getElementById("panel-rows");

const EMPTY_DISC = 132;
const PANEL_WIDTH = 236; // as in wheel.css
const PANEL_CORNER = 144; // from its middle to a corner

let infoIndex = -1; // which circle is INFO, if any

function setText(first, next) {
  top_.textContent = first;
  second.textContent = next;
}

// "350kb", as in the mockup.
function formatSize(bytes) {
  const units = ["b", "kb", "mb", "gb", "tb"];
  let value = bytes;
  let unit = 0;
  while (value >= 1000 && unit < units.length - 1) {
    value /= 1000;
    unit += 1;
  }
  const shown = value >= 100 || unit === 0 ? Math.round(value) : value.toFixed(1);
  return `${shown}${units[unit]}`;
}

function setRows(title, rows) {
  panelTitle.textContent = title;
  panelRows.replaceChildren(
    ...rows.flatMap(([label, value]) => {
      const dt = document.createElement("dt");
      const dd = document.createElement("dd");
      dt.textContent = label;
      dd.textContent = value;
      return [dt, dd];
    }),
  );
}

listen("wheel:catch", () => {
  body.dataset.mode = "catch";
});

listen("wheel:open", ({ payload }) => {
  lines.replaceChildren();
  circles.replaceChildren();
  body.classList.remove("info", "near");
  mark.textContent = "©";
  infoIndex = payload.items.findIndex((item) => item.id === "info");
  setRows("Reading…", []);
  if (payload.items.length === 0) {
    disc.setAttribute("r", EMPTY_DISC);
    setText("NO COMMON", "FORMAT");
    body.dataset.mode = "empty";
    return;
  }
  disc.setAttribute("r", payload.disc);
  for (const item of payload.items) {
    if (!item.disabled) lines.append(WheelDraw.line(item.x, item.y, payload.circle));
    circles.append(WheelDraw.circle(item, item.x, item.y, payload.circle));
  }
  // The panel has to fit in the space inside the ring.
  const [first] = payload.items;
  const free = Math.hypot(first.x, first.y) - payload.circle;
  panel.style.setProperty("--panel-scale", Math.min(1, free / PANEL_CORNER));
  const count = payload.count === 1 ? "1 FILE" : `${payload.count} FILES`;
  setText(formatSize(payload.total_bytes), count);
  body.dataset.mode = "open";
});

listen("wheel:hover", ({ payload }) => {
  [...circles.children].forEach((el, i) => el.classList.toggle("hover", i === payload));
  body.classList.toggle("info", infoIndex >= 0 && payload === infoIndex);
});

listen("wheel:info", ({ payload }) => setRows(payload.title, payload.rows));

// Dropped on INFO: only the panel stays, until it's clicked.
listen("wheel:pin", ({ payload: [width] }) => {
  disc.setAttribute("r", 0);
  panel.style.setProperty("--panel-scale", width / PANEL_WIDTH);
  body.dataset.mode = "info";
});

listen("wheel:near", ({ payload }) => {
  body.classList.toggle("near", payload);
  mark.textContent = payload ? "×" : "©";
});

// Rust only lets clicks reach this window on the button or the panel.
document.addEventListener("mousedown", () => invoke("wheel_click"));

listen("wheel:progress", ({ payload }) => {
  disc.setAttribute("r", payload.disc);
  setText(`${payload.percent}%`, `${payload.done}/${payload.total}`);
  body.dataset.mode = "busy";
});

listen("wheel:hide", () => {
  body.dataset.mode = "hidden";
});
