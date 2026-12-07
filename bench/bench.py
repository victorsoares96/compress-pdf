#!/usr/bin/env python3
"""Benchmark: lopdf (Rust) vs Ghostscript on PDF compression.

Usage:
    python3 bench/bench.py [--runs 3] file1.pdf [file2.pdf ...]

For each input and engine it records output size, wall/CPU time, peak RSS,
page count (pdfinfo) and visual fidelity: PSNR of pages 1 and middle,
rendered with pdftoppm (poppler, independent of both engines) at 72 dpi
against the original. Results go to stdout and bench/results.md; outputs
and renders go to bench/out/ (gitignored).

Requires: gs, pdfinfo, pdftoppm, /usr/bin/time and the release binary at
bench/lopdf-compress/target/release/lopdf-compress (cargo build --release).
"""

import argparse
import json
import math
import os
import re
import shutil
import statistics
import subprocess
import sys
from pathlib import Path

BENCH = Path(__file__).resolve().parent
OUT = BENCH / "out"
LOPDF_BIN = BENCH / "lopdf-compress" / "target" / "release" / "lopdf-compress"
USE_CACHE = True

GS = ["gs", "-q", "-dSAFER", "-dBATCH", "-dNOPAUSE", "-sDEVICE=pdfwrite", "-dCompatibilityLevel=1.5"]

ENGINES = {
    "gs /ebook": lambda i, o: GS + ["-dPDFSETTINGS=/ebook", f"-sOutputFile={o}", str(i)],
    "gs /screen": lambda i, o: GS + ["-dPDFSETTINGS=/screen", f"-sOutputFile={o}", str(i)],
    "lopdf 150dpi q60": lambda i, o: [str(LOPDF_BIN), str(i), str(o), "--dpi", "150", "--quality", "60"],
    "lopdf 72dpi q50": lambda i, o: [str(LOPDF_BIN), str(i), str(o), "--dpi", "72", "--quality", "50"],
    "lopdf lossless": lambda i, o: [str(LOPDF_BIN), str(i), str(o), "--no-images"],
}


def slug(text: str) -> str:
    return re.sub(r"[^a-zA-Z0-9]+", "-", text).strip("-").lower()


def page_count(pdf: Path) -> int | None:
    res = subprocess.run(["pdfinfo", str(pdf)], capture_output=True, text=True)
    m = re.search(r"^Pages:\s+(\d+)", res.stdout, re.M)
    return int(m.group(1)) if m else None


def render(pdf: Path, page: int, dest: Path) -> Path | None:
    """Render one page to PPM with pdftoppm; returns the file path."""
    prefix = dest.with_suffix("")
    res = subprocess.run(
        ["pdftoppm", "-r", "72", "-f", str(page), "-l", str(page), "-singlefile", str(pdf), str(prefix)],
        capture_output=True,
    )
    out = prefix.with_suffix(".ppm")
    return out if res.returncode == 0 and out.exists() else None


def read_ppm(path: Path) -> tuple[int, int, bytes]:
    data = path.read_bytes()
    tokens, pos = [], 0
    while len(tokens) < 4:
        while data[pos : pos + 1].isspace():
            pos += 1
        if data[pos : pos + 1] == b"#":
            pos = data.index(b"\n", pos) + 1
            continue
        end = pos
        while not data[end : end + 1].isspace():
            end += 1
        tokens.append(data[pos:end])
        pos = end
    pos += 1
    assert tokens[0] == b"P6", f"unexpected PPM magic {tokens[0]!r}"
    return int(tokens[1]), int(tokens[2]), data[pos:]


def psnr(a: Path, b: Path) -> float | None:
    wa, ha, pa = read_ppm(a)
    wb, hb, pb = read_ppm(b)
    if (wa, ha) != (wb, hb):
        return None
    se = sum((x - y) * (x - y) for x, y in zip(pa, pb))
    if se == 0:
        return math.inf
    mse = se / len(pa)
    return 10 * math.log10(255 * 255 / mse)


def timed(cmd: list[str], tfile: Path) -> tuple[int, float, float, int, str]:
    res = subprocess.run(
        ["/usr/bin/time", "-f", "%e %U %S %M", "-o", str(tfile)] + cmd, capture_output=True, text=True
    )
    wall, user, sys_, rss = tfile.read_text().strip().splitlines()[-1].split()
    return res.returncode, float(wall), float(user) + float(sys_), int(rss), (res.stdout + res.stderr).strip()


def human(n: float) -> str:
    for unit in ("B", "KB", "MB", "GB"):
        if n < 1024:
            return f"{n:.1f}{unit}"
        n /= 1024
    return f"{n:.1f}TB"


def bench_file(src: Path, runs: int) -> list[dict]:
    work = OUT / slug(src.stem)
    work.mkdir(parents=True, exist_ok=True)
    pages = page_count(src)
    sample_pages = sorted({1, max(1, (pages or 1) // 2)})
    refs = {p: render(src, p, work / f"original-p{p}.ppm") for p in sample_pages}
    rows = []
    for engine, build in ENGINES.items():
        out = work / f"{slug(engine)}.pdf"
        tfile = work / f"{slug(engine)}.time"
        cache = work / f"{slug(engine)}.json"
        # gs results do not change between prototype iterations: reuse them
        # unless --no-cache, the input changed, or runs differ.
        if engine.startswith("gs") and USE_CACHE and cache.exists() and out.exists():
            cached = json.loads(cache.read_text())
            if cached.get("orig") == src.stat().st_size and cached.get("runs") == runs:
                rows.append(cached["row"])
                print(f"  {engine:<18} cached", file=sys.stderr)
                continue
        walls, cpus, rsses, note = [], [], [], ""
        status = "ok"
        for _ in range(runs):
            code, wall, cpu, rss, log = timed(build(src, out), tfile)
            if code == 3:
                status, note = "skipped", log
                break
            if code != 0:
                status, note = "error", log[-300:]
                break
            walls.append(wall)
            cpus.append(cpu)
            rsses.append(rss)
            if engine.startswith("lopdf"):
                try:
                    stats = json.loads(log.splitlines()[-1])
                    skipped = {k: v for k, v in stats["skipped"].items() if v}
                    note = (
                        f"dedupe {stats['byte_deduped']}+{stats['pixel_deduped']}; "
                        f"{stats['recompressed']}/{stats['images_total']} imgs; skipped {skipped or '-'}"
                    )
                except (ValueError, IndexError, KeyError):
                    note = log[-200:]
        row = {"file": src.name, "engine": engine, "status": status, "note": note, "orig": src.stat().st_size}
        if status == "ok":
            out_pages = page_count(out)
            scores = []
            for p, ref in refs.items():
                got = render(out, p, work / f"{slug(engine)}-p{p}.ppm")
                scores.append(psnr(ref, got) if ref and got else None)
            valid = [s for s in scores if s is not None]
            row.update(
                size=out.stat().st_size,
                wall=statistics.median(walls),
                cpu=statistics.median(cpus),
                rss_mb=max(rsses) / 1024,
                pages_ok=out_pages == pages,
                psnr=min(valid) if valid else None,
            )
        rows.append(row)
        if engine.startswith("gs") and status == "ok":
            cache.write_text(json.dumps({"orig": row["orig"], "runs": runs, "row": row}))
        print(f"  {engine:<18} {status}", file=sys.stderr)
    return rows


def table(rows: list[dict]) -> str:
    head = "| file | engine | size | redução | wall (s) | cpu (s) | RSS (MB) | páginas | PSNR min (dB) | nota |"
    lines = [head, "|" + "---|" * 10]
    for r in rows:
        if r["status"] != "ok":
            lines.append(f"| {r['file']} | {r['engine']} | — | — | — | — | — | — | — | {r['status']}: {r['note']} |")
            continue
        red = 100 * (1 - r["size"] / r["orig"])
        ps = "∞" if r["psnr"] == math.inf else (f"{r['psnr']:.1f}" if r["psnr"] is not None else "—")
        lines.append(
            f"| {r['file']} ({human(r['orig'])}) | {r['engine']} | {human(r['size'])} | {red:.1f}% | "
            f"{r['wall']:.2f} | {r['cpu']:.2f} | {r['rss_mb']:.0f} | {'ok' if r['pages_ok'] else 'DIFERENTE'} | "
            f"{ps} | {r['note']} |"
        )
    return "\n".join(lines)


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--runs", type=int, default=3)
    ap.add_argument("--no-cache", action="store_true", help="re-run Ghostscript even if cached")
    ap.add_argument("files", nargs="+", type=Path)
    args = ap.parse_args()
    global USE_CACHE
    USE_CACHE = not args.no_cache

    missing = [t for t in ("gs", "pdfinfo", "pdftoppm") if not shutil.which(t)]
    if missing:
        sys.exit(f"faltando: {', '.join(missing)}")
    if not LOPDF_BIN.exists():
        print(f"aviso: {LOPDF_BIN} não existe; engines lopdf vão falhar (rode cargo build --release)", file=sys.stderr)

    rows = []
    for f in args.files:
        print(f"{f.name}", file=sys.stderr)
        rows += bench_file(f.resolve(), args.runs)
    md = table(rows)
    (BENCH / "results.md").write_text(
        f"# Benchmark lopdf vs Ghostscript\n\nruns={args.runs}, CPUs={os.cpu_count()}, "
        f"gs={subprocess.run(['gs', '--version'], capture_output=True, text=True).stdout.strip()}\n\n{md}\n"
    )
    print(md)


if __name__ == "__main__":
    main()
