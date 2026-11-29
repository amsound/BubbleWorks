#!/usr/bin/env python3
"""The graphics audit's report: reads dist/audit/<run>/<pc>/<renderer>/results.json (from
scripts/graphics-audit.sh) and writes <run>/report.html, one page that compares every PC
and renderer: response times, drawing time and processor use per phase, and each
screenshot beside the software renderer's with the pixels that differ marked.

Standard library only. Screenshots are embedded, so the page works opened from disk.
"""

import base64
import html
import json
import statistics
import sys
from pathlib import Path


def load(run: Path):
    pcs = {}
    for res in sorted(run.glob("*/*/results.json")):
        try:
            data = json.loads(res.read_text())
        except (OSError, ValueError) as e:
            print(f"skipped {res}: {e}", file=sys.stderr)
            continue
        data["_dir"] = res.parent
        pcs.setdefault(res.parent.parent.name, {})[res.parent.name] = data
    return pcs


def ms(values):
    if not values:
        return "–"
    return f"{statistics.median(values):.0f} <small>(max {max(values):.0f})</small>"


def phase(data, name):
    return next((p for p in data.get("phases", []) if p["name"] == name), None)


def cell(p, key, fmt):
    return fmt.format(p[key]) if p and key in p else "–"


ORDER = ["software", "femtovg", "wgpu", "skia"]
NAMES = {
    "software": "Software",
    "femtovg": "OpenGL (femtovg)",
    "wgpu": "Direct3D 12 / Metal (femtovg-wgpu)",
    "skia": "Skia",
}


def renderers(runs):
    return sorted(runs, key=lambda r: ORDER.index(r) if r in ORDER else 99)


def image(path: Path):
    if not path.exists():
        return None
    return "data:image/png;base64," + base64.b64encode(path.read_bytes()).decode()


def report(run: Path) -> str:
    pcs = load(run)
    out = []
    w = out.append
    w("<!doctype html><html><head><meta charset='utf-8'>")
    w("<meta name='viewport' content='width=device-width, initial-scale=1'>")
    w(f"<title>Graphics audit {html.escape(run.name)}</title><style>")
    w(""":root{--bg:#fff;--fg:#1d1d1f;--weak:#6e6e73;--line:#d2d2d7;--head:#f5f5f7;--good:#1a7f37;--bad:#c62828}
@media (prefers-color-scheme: dark){:root{--bg:#1c1c1e;--fg:#f2f2f7;--weak:#a1a1a6;--line:#3a3a3c;--head:#2c2c2e;--good:#4cc36e;--bad:#ff6b6b}}
body{background:var(--bg);color:var(--fg);font:14px/1.45 -apple-system,'Segoe UI',system-ui,sans-serif;margin:0;padding:24px 16px;max-width:1400px;margin:auto}
h1{font-size:22px;margin:0 0 4px} h2{font-size:18px;margin:32px 0 8px;border-bottom:1px solid var(--line);padding-bottom:4px}
h3{font-size:15px;margin:20px 0 6px} small,.weak{color:var(--weak)}
.scroll{overflow-x:auto} table{border-collapse:collapse;margin:6px 0 12px;min-width:600px}
th,td{border:1px solid var(--line);padding:5px 8px;text-align:right;white-space:nowrap} th{background:var(--head);font-weight:600}
td:first-child,th:first-child{text-align:left}
.shots{display:grid;grid-template-columns:repeat(auto-fit,minmax(280px,1fr));gap:12px}
.shot figure{margin:0} .shot img,.shot canvas{width:100%;border:1px solid var(--line);image-rendering:auto}
.diff{font-weight:600} .ok{color:var(--good)} .warn{color:var(--bad)}
""")
    w("</style></head><body>")
    w(f"<h1>Graphics audit</h1><div class='weak'>Run {html.escape(run.name)}. "
      "Times are from Bubble's own action to its next finished frame (the press itself and the "
      "screen's refresh come on top). Processor use is Bubble's, as a share of one core: all threads, then the interface thread "
      "(layout and drawing; a GPU driver may do more on its own threads) and the rest (audio, loading). "
      "A flash cannot be measured here: it is checked by eye.</div>")
    if not pcs:
        w("<p>No results found.</p>")
    for pc, runs in sorted(pcs.items()):
        first = next(iter(runs.values()))
        w(f"<h2>{html.escape(pc)} <small>{html.escape(first.get('machine', ''))} · "
          f"{html.escape(first.get('os', ''))} {html.escape(first.get('arch', ''))} · "
          f"scale {first.get('scale', '?')} · window {first.get('window', ['?', '?'])[0]}×"
          f"{first.get('window', ['?', '?'])[1]} · Bubble {html.escape(first.get('bubble', ''))}</small></h2>")
        # Response times.
        w("<h3>Response: action to finished frame, ms (median, max)</h3><div class='scroll'><table>")
        w("<tr><th>Renderer</th><th>Page change</th><th>Edit toggle</th><th>Play</th><th>Progress style</th><th>Quick edit</th></tr>")
        for r in renderers(runs):
            lat = runs[r].get("latency_ms", {})
            w(f"<tr><td>{NAMES.get(r, r)}</td><td>{ms(lat.get('page'))}</td><td>{ms(lat.get('edit'))}</td>"
              f"<td>{ms(lat.get('play'))}</td><td>{ms(lat.get('progress style'))}</td><td>{ms(lat.get('quick edit'))}</td></tr>")
        w("</table></div>")
        # Phases.
        names = []
        for r in runs.values():
            for p in r.get("phases", []):
                if p["name"] not in names:
                    names.append(p["name"])
        w("<h3>Drawing and processor use per phase</h3><div class='scroll'><table>")
        w("<tr><th>Phase</th><th>Renderer</th><th>Frames/s</th><th>Draw avg ms</th><th>Draw 95% ms</th>"
          "<th>Draw max ms</th><th>CPU %</th><th>Interface thread %</th><th>Audio and the rest %</th></tr>")
        for n in names:
            for i, r in enumerate(renderers(runs)):
                p = phase(runs[r], n)
                w(f"<tr><td>{html.escape(n) if i == 0 else ''}</td><td>{NAMES.get(r, r)}</td>"
                  f"<td>{cell(p, 'fps', '{:.1f}')}</td><td>{cell(p, 'draw_avg_ms', '{:.2f}')}</td>"
                  f"<td>{cell(p, 'draw_p95_ms', '{:.2f}')}</td><td>{cell(p, 'draw_max_ms', '{:.2f}')}</td>"
                  f"<td>{cell(p, 'cpu_percent', '{:.1f}')}</td><td>{cell(p, 'ui_cpu_percent', '{:.1f}')}</td>"
                  f"<td>{cell(p, 'other_cpu_percent', '{:.1f}')}</td></tr>")
        w("</table></div>")
        # The PC's processor load just before each run (other programs at work).
        loads = []
        for r in renderers(runs):
            bg = runs[r]["_dir"] / "background.txt"
            if bg.exists():
                lines = [l.strip() for l in bg.read_text(errors="replace").splitlines() if l.strip()]
                if lines:
                    busiest = ", ".join(" ".join(l.split()[:1]) for l in lines[1:5])
                    loads.append(f"<li>{NAMES.get(r, r)}: {html.escape(lines[0])}"
                                 f" <small>(busiest programs: {html.escape(busiest)})</small></li>")
        if loads:
            w("<h3>Other work on the PC before each run</h3><ul>" + "".join(loads) + "</ul>")
        notes = [(r, n) for r in renderers(runs) for n in runs[r].get("notes", [])]
        if notes:
            w("<h3>Notes</h3><ul>" + "".join(
                f"<li>{NAMES.get(r, r)}: {html.escape(n)}</li>" for r, n in notes) + "</ul>")
        # Screenshots, each beside the reference (software, else the first renderer).
        ref = "software" if "software" in runs else renderers(runs)[0]
        shots = []
        for r in runs.values():
            for s in r.get("shots", []):
                if s not in shots:
                    shots.append(s)
        for s in shots:
            w(f"<h3>{html.escape(s.rsplit('.', 1)[0])} <small>compared with {NAMES.get(ref, ref)}</small></h3>")
            w("<div class='shots'>")
            ref_img = image(runs[ref]["_dir"] / s)
            for r in renderers(runs):
                src = image(runs[r]["_dir"] / s)
                if not src:
                    w(f"<div class='shot'><b>{NAMES.get(r, r)}</b><p class='weak'>no screenshot</p></div>")
                    continue
                cmp = "" if r == ref or not ref_img else f" data-ref='{ref_img}'"
                w(f"<div class='shot'><figure><b>{NAMES.get(r, r)}</b> <span class='diff'></span>"
                  f"<img src='{src}'{cmp} alt='{html.escape(s)}, {NAMES.get(r, r)}'></figure></div>")
            w("</div>")
    # Pixel comparison in the browser: share of pixels that differ clearly, and those
    # pixels marked in red over a faded copy.
    w("""<script>
for (const img of document.querySelectorAll('img[data-ref]')) {
  const ref = new Image();
  const go = () => {
    if (!img.complete || !ref.complete) return;
    const label = img.parentElement.querySelector('.diff');
    if (img.naturalWidth !== ref.naturalWidth || img.naturalHeight !== ref.naturalHeight) {
      label.textContent = `different size (${img.naturalWidth}×${img.naturalHeight})`;
      label.className = 'diff warn'; return;
    }
    const w = img.naturalWidth, h = img.naturalHeight;
    const c = document.createElement('canvas'); c.width = w; c.height = h;
    const g = c.getContext('2d');
    g.drawImage(ref, 0, 0); const a = g.getImageData(0, 0, w, h);
    g.drawImage(img, 0, 0); const b = g.getImageData(0, 0, w, h);
    const out = g.createImageData(w, h); let n = 0;
    for (let i = 0; i < a.data.length; i += 4) {
      const d = Math.abs(a.data[i]-b.data[i]) + Math.abs(a.data[i+1]-b.data[i+1]) + Math.abs(a.data[i+2]-b.data[i+2]);
      if (d > 48) { n++; out.data[i] = 230; out.data[i+1] = 30; out.data[i+2] = 30; out.data[i+3] = 255; }
      else { const v = (b.data[i] + b.data[i+1] + b.data[i+2]) / 3; out.data[i] = out.data[i+1] = out.data[i+2] = 255 - (255 - v) * 0.25; out.data[i+3] = 255; }
    }
    g.putImageData(out, 0, 0);
    const pct = 100 * n / (w * h);
    label.textContent = `${pct.toFixed(2)}% of pixels differ`;
    label.className = 'diff ' + (pct < 0.5 ? 'ok' : 'warn');
    c.title = 'Pixels that differ from the reference, in red (click for the screenshot)';
    c.onclick = () => c.replaceWith(img);
    img.onclick = () => img.replaceWith(c);
    img.title = 'Click for the differences';
  };
  img.addEventListener('load', go); ref.addEventListener('load', go);
  ref.src = img.dataset.ref; go();
}
</script></body></html>""")
    return "\n".join(out)


def main():
    if len(sys.argv) != 2:
        sys.exit("usage: audit-report.py dist/audit/<run>")
    run = Path(sys.argv[1])
    page = run / "report.html"
    page.write_text(report(run), encoding="utf-8")
    print(page)


if __name__ == "__main__":
    main()
