"""Offline CLI contract for the document workflow. argv[1] is the pod2notion binary."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

APP = Path(sys.argv.pop(1)).resolve()

TOOL = r'''
import argparse
import json
import os
from pathlib import Path
import sys

tool = Path(sys.argv[0]).name
args = sys.argv[1:]
assert not {"ELEVENLABS_API_KEY", "POD2NOTION_TELEGRAM_TOKEN"}.intersection(os.environ)
if tool == "hymt" and args == ["--version"]:
    version = os.environ.get("HYMT_FIXTURE_VERSION")
    if version:
        print("hymt", version)
        sys.exit(0)
    sys.exit(2)
with Path(os.environ["CALLS"]).open("a") as log:
    print(json.dumps([tool, *args]), file=log)
p = argparse.ArgumentParser(allow_abbrev=False)
p.add_argument("source", type=Path)
if tool == "anydoc":
    p.add_argument("-o", required=True, type=Path)
    p.add_argument("--ocr", choices=["hosted", "reject"], default="reject")
    a = p.parse_args(args)
    if a.source.suffix.lower() == ".pdf" and a.ocr == "reject":
        sys.exit(3)
    value = os.environ.get("CONVERTED", "# Converted document") + "\n"
elif tool == "hymt":
    assert args.pop(0) == "translate-doc"
    p.add_argument("--yes", action="store_true")
    p.add_argument("--no-stream", action="store_true")
    p.add_argument("--no-cache", action="store_true")
    p.add_argument("--concurrency", type=int, choices=[1], required=True)
    p.add_argument("-l", "--lang", choices=["zh", "en"], required=True)
    p.add_argument("--output", dest="o", required=True, type=Path)
    a = p.parse_args(args)
    assert a.yes and a.no_stream and a.source.suffix == ".md"
    value = f"{a.lang} {os.environ.get('EDITION', 'first')}\n" + a.source.read_text()
elif tool == "md2audio":
    assert args.pop(0) == "synth"
    p.add_argument("--voice", required=True)
    p.add_argument("--local-tts", action="store_true")
    p.add_argument("--volume")
    p.add_argument("-o", required=True, type=Path)
    a = p.parse_args(args)
    assert a.o.suffix == ".mp3" and a.source.suffix == ".md"
    assert a.volume is None or a.local_tts
    assert not a.local_tts or a.voice == "0"
    value = f"{a.voice} {a.volume} {os.environ.get('TAKE', 'first')}\n" + a.source.read_text()
else:
    raise AssertionError(tool)
a.o.write_text(value)
if os.environ.get("FAIL_STAGE") == tool:
    sys.exit(1)
if os.environ.get("EMPTY_STAGE") == tool:
    a.o.write_text("")
'''


class Workflow(unittest.TestCase):
    def setUp(self):
        work = tempfile.TemporaryDirectory()
        self.addCleanup(work.cleanup)
        self.root = Path(work.name)
        self.bin = self.root / "bin"
        self.bin.mkdir()
        for name in ("anydoc", "hymt", "md2audio"):
            path = self.bin / name
            path.write_text(f"#!{sys.executable}\n" + TOOL)
            path.chmod(0o700)
        self.source = self.root / "notes.md"
        self.source.write_text("# My notes\nA page of English prose.\n")
        self.out = self.root / "export"
        self.env = {k: os.environ[k] for k in ("TMPDIR", "TMP", "TEMP") if k in os.environ}
        self.env.update(HOME=str(self.root), PATH=str(self.bin),
                        POD2NOTION_TELEGRAM_TOKEN="fixture", ELEVENLABS_API_KEY="fixture")

    def invoke(self, *args, ok=True):
        with tempfile.NamedTemporaryFile(dir=self.root, mode="r") as log:
            proc = subprocess.run([APP, "--data-dir", self.root / "data", "doc", self.source,
                                   "-o", self.out, *args], env=dict(self.env, CALLS=log.name),
                                  cwd=self.root, capture_output=True, text=True, timeout=180)
            self.assertEqual(proc.returncode == 0, ok, proc.stderr)
            self.calls = [json.loads(line) for line in log]
        self.exports = [Path(line) for line in proc.stdout.splitlines()]
        return proc.stderr

    def tools(self):
        return [call[0] for call in self.calls]

    def test_selectors_and_language_routing(self):
        (self.bin / "anydoc").unlink()
        self.source = self.root / "notes.markdown"
        # Ignore YAML and fenced examples, including a shorter fence inside a longer one.
        self.source.write_text("---\ntitle: " + "外" * 400 + "\n---\n~~~~text\n~~~\n" +
                               "示例" * 100 + "\n~~~~\nEnglish prose.\n")
        self.invoke()
        self.assertEqual(self.tools(), ["hymt", "md2audio"])
        self.assertIn("zh", self.calls[0])
        self.assertIn("zh-CN-YunyangNeural", self.calls[1])
        md, mp3 = self.exports
        self.assertRegex(md.name, r"^notes\.zh\.[a-f0-9]{12}\.hymt\.md$")
        self.assertRegex(mp3.name, r"^notes\.zh\.[a-f0-9]{12}\.audio-[a-f0-9]{12}\.hymt\.mp3$")
        self.assertEqual(mp3.name.split(".audio-")[0] + ".hymt", md.stem)
        self.assertCountEqual(self.out.iterdir(), self.exports)

        expected = [
            (["--orig-audio"], ["md2audio"]),
            (["--translate"], ["hymt"]),
            (["--translated-audio"], ["hymt", "md2audio"]),
            (["--orig-audio", "--translate"], ["md2audio", "hymt"]),
            (["--orig-audio", "--translated-audio"], ["md2audio", "hymt", "md2audio"]),
            (["--translate", "--translated-audio"], ["hymt", "md2audio"]),
            (["--orig-audio", "--translate", "--translated-audio"], ["md2audio", "hymt", "md2audio"]),
            (["--all"], ["md2audio", "hymt", "md2audio"]),
        ]
        self.source = self.root / "notes.TXT"
        for i, (args, tools) in enumerate(expected):
            with self.subTest(args=args):
                original = f"第{i}页。中文正文，这是需要朗读的一句话。\n"
                self.source.write_text(original)
                self.invoke(*args)
                self.assertEqual(self.tools(), tools)
                for call in self.calls:
                    if call[0] == "hymt":
                        self.assertIn("en", call)
                    elif call is self.calls[0]:
                        self.assertIn("zh-CN-YunyangNeural", call)
                    else:
                        self.assertIn("en-US-JennyNeural", call)
                self.assertEqual(self.source.read_text(), original)

        self.invoke("--all", "--to", "zh", "--orig-voice", "Original", "--trans-voice", "Translated")
        self.assertEqual(self.tools(), ["md2audio", "hymt", "md2audio"])
        self.assertIn("Original", self.calls[0])
        self.assertIn("zh", self.calls[1])
        self.assertIn("Translated", self.calls[2])
        self.invoke("--all", "--voice", "ambiguous", ok=False)
        self.assertEqual(self.tools(), [])

    def test_single_voice_and_local_tts_cache_keys(self):
        self.invoke("--orig-audio", "--voice", "en-US-JennyNeural")
        self.assertIn("en-US-JennyNeural", self.calls[0])
        self.invoke("--orig-audio", "--local-tts", "--volume", "1.25")
        self.assertEqual(self.tools(), ["md2audio"])
        self.assertIn("--local-tts", self.calls[0])
        self.assertIn("0", self.calls[0])
        self.assertIn("1.25", self.calls[0])
        self.invoke("--orig-audio", "--local-tts", "--volume", "1.25")
        self.assertEqual(self.calls, [])
        self.invoke("--orig-audio", "--local-tts", "--volume", "1.50")
        self.assertEqual(self.tools(), ["md2audio"])
        self.invoke("--translated-audio", "--voice", "Translated")
        self.assertEqual(self.tools(), ["hymt", "md2audio"])
        self.assertIn("Translated", self.calls[1])

    def test_local_voice_overrides_select_only_melo_speaker(self):
        self.invoke("--all", "--orig-voice", "00", "--trans-voice", "0", "--local-tts")
        self.assertEqual(self.tools(), ["md2audio", "hymt", "md2audio"])
        for call in (self.calls[0], self.calls[2]):
            self.assertEqual(call[call.index("--voice") + 1], "0")
        self.invoke("--orig-audio", "--local-tts", "--voice", "0")
        self.assertEqual(self.calls, [])
        for selector, flag, value in [("--orig-audio", "--voice", "1"),
                                      ("--translated-audio", "--trans-voice", "en-US-JennyNeural")]:
            self.assertIn("voice ID 0", self.invoke(selector, "--local-tts", flag, value, ok=False))
            self.assertEqual(self.calls, [])

    def test_missing_tools_ocr_and_utf8(self):
        self.source = self.root / "scan.PDF"
        self.source.write_bytes(b"document fixture")
        self.assertIn("requires OCR", self.invoke("--translate", ok=False))
        self.assertEqual(self.tools(), ["anydoc"])
        self.assertNotIn("hosted", self.calls[0])
        self.invoke("--ocr-hosted", "--translate")
        self.assertEqual(self.tools(), ["anydoc", "hymt"])
        self.assertIn("hosted", self.calls[0])
        self.source = self.root / "input.docx"
        self.source.write_bytes(b"another fixture")
        (self.bin / "anydoc").unlink()
        self.assertIn("anydoc", self.invoke("--orig-audio", ok=False))
        self.assertEqual(self.calls, [])
        self.source = self.root / "notes.md"
        (self.bin / "hymt").unlink()
        self.assertIn("hymt", self.invoke("--translate", ok=False))
        self.invoke("--orig-audio")
        (self.bin / "md2audio").unlink()
        self.assertIn("md2audio", self.invoke("--orig-audio", "--resynthesize", ok=False))
        self.source.write_bytes(bytes([255]))
        self.assertIn("UTF-8", self.invoke("--orig-audio", ok=False))
        self.assertEqual(self.calls, [])

    def test_atomic_forced_reruns_and_dependency_invalidation(self):
        self.source = self.root / "report.docx"
        self.source.write_bytes(b"input document")
        self.env["HYMT_FIXTURE_VERSION"] = "0.1.0"
        self.invoke("--all")
        self.assertEqual(self.tools(), ["anydoc", "md2audio", "hymt", "md2audio"])
        cache, = (self.root / "data/docs").iterdir()
        meta = json.loads((cache / "source.json").read_text())
        self.assertEqual(meta["blake3"], cache.name)
        self.assertEqual(len(cache.name), 64)
        def outputs():
            return {p.name: p.read_bytes() for p in self.out.iterdir()}

        previous = outputs()
        first_md, first_mp3 = self.exports[1:]
        self.assertTrue(first_md.name.endswith(".hymt-v0.1.0.md"))
        self.assertTrue(first_mp3.name.endswith(".hymt-v0.1.0.mp3"))
        receipt, = (cache / "translation").rglob("current.json")
        sum_ = json.loads(receipt.read_text())
        self.assertIsInstance(sum_, str)
        self.assertEqual(json.loads(receipt.with_name(f"{sum_}.hymt-version.json").read_text()), "0.1.0")
        self.env["HYMT_FIXTURE_VERSION"] = "0.2.0"
        for variable, stage, flag in [
                ("FAIL_STAGE", "anydoc", "--reconvert"),
                ("FAIL_STAGE", "hymt", "--retranslate"),
                ("EMPTY_STAGE", "md2audio", "--resynthesize")]:
            with self.subTest(stage=stage):
                self.env.update({variable: stage, "CONVERTED": "Updated source",
                                 "EDITION": "second", "TAKE": "second"})
                self.invoke("--all", flag, ok=False)
                self.assertEqual(self.tools(), [stage])
                del self.env[variable]
                self.invoke("--all")
                self.assertEqual(self.calls, [])
                self.assertEqual(outputs(), previous)

        self.invoke("--all", "--retranslate")
        self.assertEqual(self.tools(), ["hymt", "md2audio"])
        self.assertIn("--no-cache", self.calls[0])
        self.assertEqual(outputs()["report.original.mp3"], previous["report.original.mp3"])
        _, second_md, second_mp3 = self.exports
        self.assertTrue(second_md.name.endswith(".hymt-v0.2.0.md"))
        self.assertNotEqual(second_md, first_md)
        self.assertNotEqual(second_mp3, first_mp3)
        self.assertEqual(first_mp3.read_bytes(), previous[first_mp3.name])
        self.invoke("--all", "--reconvert")
        self.assertEqual(self.tools(), ["anydoc", "md2audio", "hymt", "md2audio"])
        self.invoke("--all", "--reconvert")
        self.assertEqual(self.tools(), ["anydoc"])
        self.env["TAKE"] = "third"
        _, converted_md, converted_mp3 = self.exports
        converted_audio = converted_mp3.read_bytes()
        self.invoke("--all", "--resynthesize")
        self.assertEqual(self.tools(), ["md2audio", "md2audio"])
        _, resynth_md, resynth_mp3 = self.exports
        self.assertNotEqual(resynth_mp3, converted_mp3)
        self.assertEqual(converted_mp3.read_bytes(), converted_audio)
        self.assertEqual(resynth_md, converted_md)
        other = self.root / "new-export"
        self.out = other
        self.invoke("--all")
        self.assertEqual(self.calls, [])
        self.assertEqual(len(list(other.iterdir())), 3)
        self.assertEqual(self.source.read_bytes(), b"input document")

    def test_failed_later_stage_resumes_and_target_switch_reuses_conversion(self):
        self.source = self.root / "slides.pptx"
        self.source.write_bytes(b"presentation fixture")
        self.env["FAIL_STAGE"] = "md2audio"
        self.invoke("--translated-audio", ok=False)
        self.assertEqual(self.tools(), ["anydoc", "hymt", "md2audio"])
        only_md, = self.out.iterdir()
        self.assertRegex(only_md.name, r"^slides\.zh\.[a-f0-9]{12}\.hymt\.md$")
        del self.env["FAIL_STAGE"]
        self.invoke("--translated-audio")
        self.assertEqual(self.tools(), ["md2audio"])
        self.invoke("--translate", "--to", "en")
        self.assertEqual(self.tools(), ["hymt"])
        self.invoke("--translate", "--to", "zh")
        self.assertEqual(self.calls, [])

    def test_checksum_and_source_preservation(self):
        original = self.source.read_bytes()
        self.invoke("--translate")
        destination, = self.exports
        destination.unlink()
        destination.symlink_to(self.source)
        self.assertIn("input document", self.invoke("--translate", ok=False))
        self.assertTrue(destination.is_symlink())
        self.assertEqual(self.source.read_bytes(), original)
        destination.unlink()
        self.invoke("--translate")
        self.assertEqual(self.calls, [])
        cache, = (self.root / "data/docs").iterdir()
        translated, = (cache / "translation").rglob("*.md")
        translated.write_text("changed cached translation")
        self.invoke("--translate", ok=False)
        self.assertEqual(self.calls, [])
        self.invoke("--translate", "--retranslate")
        self.assertEqual(self.tools(), ["hymt"])
        self.assertEqual(self.source.read_bytes(), original)


if __name__ == "__main__":
    unittest.main()
