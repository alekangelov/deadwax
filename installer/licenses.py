"""Gathers the licences of everything that is built into Deadwax into one file."""
import json, pathlib, subprocess, sys

target = "x86_64-pc-windows-msvc"
meta = json.loads(subprocess.run(["cargo", "metadata", "--locked", "--format-version", "1", "--filter-platform", target], capture_output=True, check=True).stdout)
used = {n["id"] for n in meta["resolve"]["nodes"]}
out, texts = ["Deadwax is made with the work of others. Their names and licences:", ""], {}
packages = sorted((p for p in meta["packages"] if p["id"] in used and p["source"]), key=lambda p: p["name"])
for p in packages:
    out.append(f"{p['name']} {p['version']}  ({p['license'] or 'see below'})  {p['repository'] or ''}")
    home = pathlib.Path(p["manifest_path"]).parent
    for f in sorted(home.rglob("*")):
        if f.is_file() and f.suffix.lower() in ("", ".txt", ".md", ".mit", ".apache") and f.stem.upper().split("-")[0].split("_")[0] in ("LICENSE", "LICENCE", "COPYING", "NOTICE", "COPYRIGHT", "UNLICENSE"):
            text = f.read_text("utf8", "replace").strip()
            texts.setdefault(text, []).append(f"{p['name']} {p['version']}")
for f in sorted(pathlib.Path("ui/fonts").glob("OFL-*.txt")):
    texts.setdefault(f.read_text("utf8").strip(), []).append(f.stem[4:] + " (typeface, renamed and cut down)")
for f in sorted(pathlib.Path("src/yt").glob("*.js")):
    head = f.read_text("utf8").split("*/", 1)[0].removeprefix("/*!")
    texts.setdefault("\n".join(l.strip().removeprefix("*").strip() for l in head.splitlines()).strip(), []).append(f.name + " (from yt-dlp/ejs)")
texts.setdefault("Microsoft Visual C++ Runtime. Copyright (c) Microsoft Corporation. Passed along unchanged under the Visual Studio licence terms.", []).append("msvcp140.dll, vcruntime140.dll, vcruntime140_1.dll")
for text, who in texts.items():
    out += ["", "=" * 90, ", ".join(dict.fromkeys(who)), "=" * 90, "", text]
pathlib.Path(sys.argv[1]).write_text("\n".join(out) + "\n", "utf8")
print(len(packages), "packages,", len(texts), "licence texts")
