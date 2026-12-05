#!/usr/bin/env python3
"""Optional local adapter for selective ASR. Preinstall the pinned snapshot before running."""
import json
import math
from pathlib import Path
import subprocess
import sys

import numpy as np
from faster_whisper import WhisperModel

MODEL = "Systran/faster-whisper-base.en"
REVISION = "3d3d5dee26484f91867d81cb899cfcf72b96be6c"


def main():
    if len(sys.argv) != 2:
        raise SystemExit("usage: whisper_window.py WINDOW.flac")
    source = Path(sys.argv[1]).resolve(strict=True)
    if not source.is_file():
        raise SystemExit("expected a local regular FLAC")
    path = Path.home() / ".cache/huggingface/hub/models--Systran--faster-whisper-base.en/snapshots" / REVISION
    model = WhisperModel(str(path.resolve(strict=True)), device="cpu", compute_type="int8",
                         cpu_threads=4, local_files_only=True)
    pcm = subprocess.check_output(["ffmpeg", "-nostdin", "-v", "error",
        "-protocol_whitelist", "file", "-format_whitelist", "flac", "-i", source,
        "-map", "0:a:0", "-ac", "1", "-ar", "16000", "-f", "f32le", "-"])
    sound = np.frombuffer(pcm, dtype="<f4")
    spans, _ = model.transcribe(sound, language="en", beam_size=5, vad_filter=False,
                                condition_on_previous_text=False, word_timestamps=True)
    words = [dict(text=w.word.strip(), start=w.start, end=w.end,
                  logprob=math.log(w.probability) if w.probability > 0 else None)
             for block in spans for w in block.words]
    print(json.dumps(dict(text=" ".join(w["text"] for w in words), words=words)))


if __name__ == "__main__":
    main()
