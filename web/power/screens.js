"use strict";
// Shared by the panel and the desktop: a computer's screens, drawn to scale.

function screenName(screen) {
  return screen.name.replace(/^\\\\\.\\DISPLAY/, "Display ");
}

/** Fills `box` with a button per screen. `pick` gets the screen tapped. */
function drawScreens(box, screens, { current = null, label = "Open", pick }) {
  const left = Math.min(...screens.map(s => s.x));
  const top = Math.min(...screens.map(s => s.y));
  const width = Math.max(1, Math.max(...screens.map(s => s.x + s.width)) - left);
  const height = Math.max(1, Math.max(...screens.map(s => s.y + s.height)) - top);
  box.style.setProperty("--aspect", width / height);
  box.replaceChildren(...screens.map(screen => {
    const button = document.createElement("button");
    button.type = "button";
    button.className = "screen";
    button.dataset.screen = screen.index;
    button.style.left = (screen.x - left) / width * 100 + "%";
    button.style.top = (screen.y - top) / height * 100 + "%";
    button.style.width = screen.width / width * 100 + "%";
    button.style.height = screen.height / height * 100 + "%";
    const face = document.createElement("span");
    face.className = "face";
    const name = document.createElement("b");
    name.textContent = screenName(screen);
    const size = document.createElement("span");
    size.textContent = screen.width + "×" + screen.height;
    face.append(name, size);
    button.append(face);
    button.setAttribute("aria-label", `${label} ${name.textContent}, ${size.textContent}${screen.primary ? ", main screen" : ""}`);
    if (screen.index === current) button.setAttribute("aria-current", "true");
    button.addEventListener("click", () => pick(screen));
    return button;
  }));
}
