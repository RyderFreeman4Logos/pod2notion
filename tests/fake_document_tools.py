#!/usr/bin/env python3
"""Document-only doubles. The episode workflow keeps its stricter dialogue fixtures."""
import argparse
import hashlib
import json
import os
import signal
import sys
from pathlib import Path

root = Path(os.environ["MOCK_ROOT"])
name = Path(sys.argv[0]).name
args = sys.argv[1:]
if name == "hymt" and args == ["--version"]:
    version = root / "hymt-version"
    if version.is_file():
        print("hymt", version.read_text().strip(), "(git 0123456789abcdef)")
        sys.exit(0)
    sys.exit(2)
if name == "hymt" and "-o" in args:
    assert not {"POD2NOTION_TELEGRAM_TOKEN", "ELEVENLABS_API_KEY"}.intersection(os.environ)
    assert args[args.index("-l") + 1] == "zh"
    with (root / "title-calls").open("a") as log:
        print(sys.stdin.read(), file=log)
    Path(args[args.index("-o") + 1]).write_text("中文/会议纪要")
    sys.exit(0)
if (root / "overlap").is_fifo():
    signal.alarm(10)
    with (root / "overlap").open("w" if name == "hymt" else "r"):
        pass
    signal.alarm(0)
with (root / "calls").open("a") as log:
    print(json.dumps([name, *args]), file=log)
assert not {"POD2NOTION_TELEGRAM_TOKEN", "ELEVENLABS_API_KEY"}.intersection(os.environ)

parser = argparse.ArgumentParser()
parser.add_argument("source", type=Path)
if name == "hymt":
    assert args.pop(0) == "translate-doc"
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("-l", "--lang", required=True)
    parser.add_argument("-y", "--yes", action="store_true")
    parser.add_argument("--no-stream", action="store_true")
    parser.add_argument("--concurrency", type=int, choices=[1], required=True)
    opt = parser.parse_args(args)
    opt.output.write_text(f"Translation ({opt.lang})\n" + opt.source.read_text() + os.environ.get("TRANSLATION_SUFFIX", ""))
elif name == "md2audio":
    assert args.pop(0) == "synth"
    parser.add_argument("--no-strip", action="store_true", required=True)
    parser.add_argument("-o", "--output", type=Path, required=True)
    parser.add_argument("--voice", required=True)
    parser.add_argument("--volume")
    parser.add_argument("--local-tts", action="store_true")
    opt = parser.parse_args(args)
    source = opt.source.read_bytes()
    assert source
    # An ID3v1 title distinguishes syntheses while keeping the MP3 playable by ffmpeg.
    title = hashlib.sha256(source + opt.voice.encode()).hexdigest().encode()[:30]
    opt.output.write_bytes((root / "tts.mp3").read_bytes() + b"TAG" + title + bytes(95))
elif name == "anydoc":
    parser.add_argument("-o", type=Path, required=True)
    parser.add_argument("--ocr", choices=("reject", "hosted"), default="reject")
    opt = parser.parse_args(args)
    assert opt.source.is_file()
    if (root / "scanned").exists() and opt.ocr != "hosted":
        sys.exit(3)
    opt.o.write_text("# Converted fixture\n\nThe meeting begins at noon.\n")
else:
    raise AssertionError(name)
