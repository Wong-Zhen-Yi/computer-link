// A made-up desktop: wallpaper, two windows and a taskbar.
export function desktopSvg(w, h, tint = "#1b3a5c") {
  const bar = Math.round(h * 0.045);
  const lines = (x, y, n, width) => Array.from({ length: n }, (_, i) =>
    `<rect x="${x}" y="${y + i * 34}" width="${width * (0.55 + ((i * 37) % 40) / 100)}" height="14" rx="7" fill="#ffffff22"/>`).join("");
  return `<svg xmlns="http://www.w3.org/2000/svg" width="${w}" height="${h}" viewBox="0 0 ${w} ${h}">
  <defs><linearGradient id="g" x1="0" y1="0" x2="1" y2="1"><stop offset="0" stop-color="${tint}"/><stop offset="1" stop-color="#0b0f17"/></linearGradient></defs>
  <rect width="${w}" height="${h}" fill="url(#g)"/>
  <g><rect x="${w * .08}" y="${h * .1}" width="${w * .5}" height="${h * .62}" rx="10" fill="#1e2228"/>
  <rect x="${w * .08}" y="${h * .1}" width="${w * .5}" height="44" rx="10" fill="#2a2f37"/>
  <circle cx="${w * .08 + 26}" cy="${h * .1 + 22}" r="7" fill="#ff7a72"/><circle cx="${w * .08 + 50}" cy="${h * .1 + 22}" r="7" fill="#f2b84b"/><circle cx="${w * .08 + 74}" cy="${h * .1 + 22}" r="7" fill="#5fd394"/>
  ${lines(w * .08 + 30, h * .1 + 80, 12, w * .4)}</g>
  <g><rect x="${w * .5}" y="${h * .3}" width="${w * .4}" height="${h * .5}" rx="10" fill="#f3f4f6"/>
  <rect x="${w * .5}" y="${h * .3}" width="${w * .4}" height="44" rx="10" fill="#d9dce1"/>
  ${lines(w * .5 + 30, h * .3 + 80, 9, w * .3).replaceAll("#ffffff22", "#1d202533")}</g>
  <rect y="${h - bar}" width="${w}" height="${bar}" fill="#0c0e12ee"/>
  ${Array.from({ length: 7 }, (_, i) => `<rect x="${w / 2 - 170 + i * 50}" y="${h - bar + bar * .2}" width="${bar * .6}" height="${bar * .6}" rx="6" fill="${["#7aa7ff", "#5fd394", "#f2b84b", "#c9a0ff", "#ff7a72", "#9aa3ad", "#56c7e8"][i]}"/>`).join("")}
  </svg>`;
}

