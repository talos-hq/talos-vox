#!/usr/bin/env bash
# Fetch English clips for the eager accuracy harness (tests/integration/eager_accuracy.rs).
#
# Downloads the 73 LibriSpeech dev-clean utterances in the public
# hf-internal-testing/librispeech_asr_dummy set (LibriSpeech is CC BY 4.0),
# converts each to 16 kHz mono 16-bit WAV, and writes its reference
# transcript beside it. Utterances shorter than MIN_SECS (default 6) are
# skipped: short clips never reach a chunk cut, so they can't show the
# difference between eager modes.
#
# Usage: scripts/fetch-accuracy-clips.sh OUT_DIR
# Needs: curl, ffmpeg, python3
set -euo pipefail

out=${1:?usage: $0 OUT_DIR}
min_secs=${MIN_SECS:-6}
mkdir -p "$out"

rows_url='https://datasets-server.huggingface.co/rows?dataset=hf-internal-testing/librispeech_asr_dummy&config=clean&split=validation&offset=0&length=100'
curl -fsSL "$rows_url" -o "$out/rows.json"

python3 -I - "$out" "$min_secs" <<'EOF'
import json, os, re, subprocess, sys, urllib.request, wave

out, min_secs = sys.argv[1], float(sys.argv[2])
rows = json.load(open(os.path.join(out, "rows.json")))["rows"]
kept = 0
for row in rows:
    r = row["row"]
    if not re.fullmatch(r"[A-Za-z0-9_-]+", r["id"]):
        sys.exit(f"unexpected clip id {r['id']!r}")
    wav = os.path.join(out, r["id"] + ".wav")
    if not os.path.exists(wav):
        raw, part = wav + ".src", wav + ".part.wav"
        urllib.request.urlretrieve(r["audio"][0]["src"], raw)
        # Convert to a temporary name so an interrupted run never leaves a
        # truncated .wav that a rerun would take as finished.
        subprocess.run(
            ["ffmpeg", "-loglevel", "error", "-y", "-i", raw,
             "-ar", "16000", "-ac", "1", "-c:a", "pcm_s16le", part],
            check=True,
        )
        os.replace(part, wav)
        os.remove(raw)
    with wave.open(wav) as w:
        secs = w.getnframes() / w.getframerate()
    if secs < min_secs:
        os.remove(wav)
        continue
    with open(os.path.join(out, r["id"] + ".txt"), "w") as f:
        f.write(r["text"] + "\n")
    kept += 1
os.remove(os.path.join(out, "rows.json"))
print(f"{kept} clips of {min_secs:g} s or longer in {out}")
EOF
