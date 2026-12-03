"""Real audio and FFmpeg only; prepare-audio must work without a bot token."""
import hashlib
import json
import os
from pathlib import Path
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

            def prepare(file, cap, policy="", ok=True):
                config.write_text(f"[telegram]\nmode='{MODE}'\nmax_upload_bytes={cap}\n"
                                  + ("endpoint='http://127.0.0.1:8081'\n" if MODE == "local" else "")
                                  + "[telegram.audio]\n" + policy)
                p = subprocess.run([APP, "--config", config, "telegram", "prepare-audio", file],
                                   env=env, capture_output=True, text=True)
                self.assertEqual(p.returncode == 0, ok, p.stderr)
                return list(map(Path, p.stdout.splitlines()))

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
            remux.write_bytes(b"bad")
            prepare(raw, 200000, "auto_compress=false", ok=False)
            self.assertFalse(list(root.rglob(".tmp*")))


if __name__ == "__main__":
    unittest.main()
