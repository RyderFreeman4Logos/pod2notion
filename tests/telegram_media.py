"""Real audio and FFmpeg only; prepare-audio must work without a bot token."""
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

APP = Path(sys.argv.pop(1)).resolve()
MODE = sys.argv.pop(1)


def ff(*args):
    return subprocess.check_output(["ffmpeg", "-nostdin", "-v", "error", *args])


def props(path):
    data = subprocess.check_output(["ffprobe", "-v", "error", "-select_streams", "a:0",
                                    "-show_entries", "stream=channels,duration", "-of", "json", path])
    return json.loads(data)["streams"][0]


def packets(path):
    data = subprocess.check_output(["ffprobe", "-v", "error", "-select_streams", "a:0",
                                    "-show_packets", "-show_entries", "packet=data_hash",
                                    "-show_data_hash", "sha256", "-of", "json", path])
    return [packet["data_hash"] for packet in json.loads(data)["packets"]]


def digest(file):
    return hashlib.sha256(file.read_bytes()).digest()


class Audio(unittest.TestCase):
    def test_delivery(self):
        with tempfile.TemporaryDirectory() as d:
            root = Path(d)
            config = root / "config.toml"
            env = {k: os.environ[k] for k in ["PATH", "TMPDIR", "TMP", "TEMP"] if k in os.environ}
            env["HOME"] = d

            # Check the actual input arguments while processing ordinary local media.
            wrappers = root / "bin"
            wrappers.mkdir()
            marker = root / "reject-one-decode"
            for tool in ("ffmpeg", "ffprobe"):
                wrapper = wrappers / tool
                real = shutil.which(tool, path=env["PATH"])
                self.assertIsNotNone(real)
                wrapper.write_text(
                    f"#!{sys.executable}\n"
                    "import os, sys\nfrom pathlib import Path\n"
                    "args = sys.argv[1:]\n"
                    "i = args.index('-i') if '-i' in args else len(args) - 1\n"
                    "opts = args[:i]\n"
                    "assert opts[opts.index('-protocol_whitelist') + 1] == 'file'\n"
                    "formats = opts[opts.index('-format_whitelist') + 1].split(',')\n"
                    "assert {'aac', 'mp3', 'wav', 'matroska'} <= set(formats)\n"
                    "assert not {'concat', 'hls'}.intersection(formats)\n"
                    f"marker = Path({str(marker)!r})\n"
                    "if marker.exists() and args[-3:] == ['-f', 'null', '-']:\n"
                    "    marker.unlink()\n    sys.exit(1)\n"
                    f"os.execv({real!r}, [{real!r}, *args])\n"
                )
                wrapper.chmod(0o700)
            env["PATH"] = str(wrappers) + os.pathsep + env["PATH"]

            def prepare(file, cap, policy="", ok=True):
                config.write_text(f"[telegram]\nmode='{MODE}'\nmax_upload_bytes={cap}\n"
                                  + ("endpoint='http://127.0.0.1:8081'\n" if MODE == "local" else "")
                                  + "[telegram.audio]\n" + policy)
                p = subprocess.run([APP, "--config", config, "telegram", "prepare-audio", file],
                                   env=env, capture_output=True, text=True)
                self.assertEqual(p.returncode == 0, ok, p.stderr)
                return list(map(Path, p.stdout.splitlines()))

            # A valid standalone CAF is readable by the host but excluded by the input policy.
            unsupported = root / "tone.caf"
            ff("-f", "lavfi", "-i", "sine=duration=0.1", "-c:a", "pcm_s16le", unsupported)
            self.assertEqual(props(unsupported)["channels"], 1)
            prepare(unsupported, 50000, ok=False)

            for ext, channels, encoder in [("m4a", 1, ["-b:a", "160k"]),
                                           ("mp3", 2, ["-q:a", "0"]),
                                           ("flac", 2, [])]:
                source = root / ("test." + ext)
                ff("-f", "lavfi", "-i", "anoisesrc=sample_rate=44100:duration=5:seed=4",
                   "-ac", str(channels), *encoder, source)
                before = digest(source)
                if ext != "flac":
                    self.assertEqual(prepare(source, source.stat().st_size), [source])
                cap = 35000 if channels == 1 else 50000
                self.assertGreater(source.stat().st_size, cap)
                for budget in [cap, 16000]:
                    parts = prepare(source, budget)
                    self.assertEqual(len(parts) > 1, budget == 16000)
                    self.assertEqual(sorted(parts), parts)
                    if ext == "m4a" and budget == 16000:
                        self.assertEqual([h for part in parts for h in packets(part)], packets(source))
                    self.assertTrue(all(0 < p.stat().st_size <= budget for p in parts))
                    self.assertTrue(all(props(p)["channels"] == channels for p in parts))
                    self.assertAlmostEqual(sum(float(props(p)["duration"]) for p in parts),
                                           5, delta=0.15 + 0.08 * len(parts))
                    times = [p.stat().st_mtime_ns for p in parts]
                    self.assertEqual(prepare(source, budget), parts)
                    self.assertEqual([p.stat().st_mtime_ns for p in parts], times)
                self.assertEqual(digest(source), before)
                prepare(source, 1024, ok=False)
                prepare(source, cap, "auto_compress=false", ok=False)
            raw = root / "wrapped.mka"
            ff("-i", root / "test.m4a", "-c:a", "copy", raw)
            remux, = prepare(raw, 200000, "auto_compress=false")
            self.assertEqual(remux.suffix, ".m4a")
            self.assertEqual(packets(remux), packets(raw))
            # Staging cleanup also runs on a cache hit and preserves published parts.
            orphan = remux.parent.parent / ".tmp-interrupted"
            orphan.mkdir()
            (orphan / "part.m4a").write_bytes(remux.read_bytes())
            self.assertEqual(prepare(raw, 200000, "auto_compress=false"), [remux])
            self.assertFalse(orphan.exists())
            ff("-y", "-f", "lavfi", "-i", "sine=duration=0.2", remux)
            prepare(raw, 200000, "auto_compress=false", ok=False)
            stereo = root / "test.mp3"
            mono_policy = "mono=true\nmax_kbps=48"
            for budget in (200000, 16000):
                mono = prepare(stereo, budget, mono_policy)
                self.assertTrue(all(props(p)["channels"] == 1 for p in mono))
                self.assertTrue(all(p.stat().st_size <= budget for p in mono))
            prepare(stereo, 200000, "max_kbps=48", ok=False)
            prepare(stereo, 200000, mono_policy + "\nauto_compress=false", ok=False)

            muxed = root / "two-tracks.mkv"
            ff("-f", "lavfi", "-i", "testsrc2=size=320x240:rate=25:duration=7",
               "-i", root / "test.m4a", "-map", "0:v", "-map", "1:a",
               "-c:v", "mpeg4", "-q:v", "3", "-c:a", "copy", muxed)
            before = digest(muxed)
            budget = (root / "test.m4a").stat().st_size + 4096
            self.assertGreater(muxed.stat().st_size, budget)
            part, = prepare(muxed, budget, "auto_compress=false")
            self.assertEqual(packets(part), packets(muxed))
            split = prepare(muxed, 16000)
            self.assertEqual([h for p in split for h in packets(p)], packets(muxed))
            self.assertLess(len(split), 16)
            self.assertEqual(digest(muxed), before)

            # Reject the first copied candidate at decode verification, then allow encoding.
            marker.touch()
            fallback, = prepare(raw, 200000, 'codec="mp3"')
            self.assertFalse(marker.exists())
            self.assertEqual(fallback.suffix, ".mp3")
            self.assertAlmostEqual(float(props(fallback)["duration"]), 5, delta=0.2)
            self.assertFalse(list(root.rglob(".tmp*")))


if __name__ == "__main__":
    unittest.main()
