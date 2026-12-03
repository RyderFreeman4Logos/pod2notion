import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

APP = Path(sys.argv.pop(1)).resolve()
URL = "https://example.org/p"

class Workflow(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.bin = self.root / "bin"
        self.bin.mkdir()
        (self.bin / "python3").symlink_to(sys.executable)
        for name in ["ntn", "elevenlabs", "yt-dlp", "ffprobe","ffmpeg"]:
            (self.bin / name).symlink_to(Path(__file__).with_name("fake_cli.py").resolve())
        self.env = {"HOME":tmp.name, "PATH":str(self.bin), "MOCK_ROOT":tmp.name}
    def call(self, *args, success=True):
        p = subprocess.run([APP, *args], cwd=self.root, env=self.env, capture_output=True, text=True)
        self.assertEqual(p.returncode==0, success, p.stderr)
        return p
    def count_asr(self):
        calls=map(json.loads, (self.root / "calls").read_text().splitlines())
        return sum(row[:3]==["elevenlabs","speech-to-text","convert"] and "--dry-run" not in row for row in calls)
    @property
    def episode(self):
        return next((self.root / ".local/share/pod2notion/episodes").iterdir())
    def test_uncertain_writes_and_offline_replay(self):
        for name in ["lose-create","lose-append"]:
            (self.root / name).touch()
        self.call(URL, success=False)
        ep=self.episode
        first=(ep/"r1/part-0000/asr.raw.json").read_bytes()
        self.call("resume",ep.name,success=False)
        result=self.call("resume",ep.name)
        self.assertEqual(result.stdout, "https://notion.so/"+"0"*32+"\n")
        self.assertEqual(self.call(URL).stdout,result.stdout)
        blocks=json.loads((self.root/"blocks").read_text())
        self.assertEqual(len(blocks),133)
        header_text="".join(r["plain_text"] for r in blocks[0]["paragraph"]["rich_text"])
        tail_text="".join(r["plain_text"] for r in blocks[-1]["paragraph"]["rich_text"])
        self.assertIn("ASR fingerprint: blake3:",header_text)
        self.assertIn("Schema: compact-v1",header_text)
        self.assertIn("Segments: 130 (S00001–S00130)",header_text)
        self.assertIn("Segments fingerprint: blake3:",header_text)
        asr_fp=next(l.split(": ",1)[1] for l in header_text.splitlines() if l.startswith("ASR fingerprint: "))
        seg_fp=next(l.split(": ",1)[1] for l in header_text.splitlines() if l.startswith("Segments fingerprint: "))
        self.assertNotEqual(asr_fp,seg_fp)
        self.assertEqual(tail_text,f"END OF TRANSCRIPT | Episode: {ep.name} | Revision: r1 | ASR fingerprint: {asr_fp} | Schema: compact-v1 | Segments: 130 (S00001–S00130) | Segments fingerprint: {seg_fp}")
        receipt=json.loads((ep/"notion/verified.json").read_text())
        self.assertEqual(receipt["schema"],"compact-v1")
        self.assertEqual(receipt["segments"],130)
        self.assertEqual(receipt["asr_fingerprint"],asr_fp)
        self.assertEqual(receipt["segments_fingerprint"],seg_fp)
        self.assertEqual(self.count_asr(),1)
        self.assertIn(b"future_field",first)
        self.env["PATH"]=""
        (ep/"download/source.m4a").unlink()
        (ep/"r1/segments.json").unlink()
        for fmt in ["md","srt","vtt"]:
            p=self.call("render",ep.name,"--stdout","--format",fmt,"-o","exports")
            self.assertEqual(p.stdout,(self.root/"exports"/f"{ep.name}.{fmt}").read_text())
            if fmt!="md":
                self.assertIn("speaker_1: word&lt;&amp;129",p.stdout)
        granular=self.call("render",ep.name,"--granular","--stdout","-o","granular-exports").stdout
        self.assertIn("Schema: granular-v1",granular)
        self.assertIn("S00001 \\[00:00:00.000\\]",granular)
        self.assertIn("Schema: compact-v1",(ep/"r1/transcript.original.md").read_text())
        raw=ep/"r1/part-0000/asr.raw.json"
        self.assertEqual(raw.read_bytes(),first)
        raw.write_bytes(first+b" ")
        self.assertIn("checksum",self.call("render",ep.name,success=False).stderr)
    def test_overwrite_page_in_place(self):
        (self.bin/"nln").symlink_to(Path(__file__).with_name("fake_cli.py").resolve())
        url=self.call(URL).stdout
        tools = {json.loads(line)[0] for line in (self.root/"calls").read_text().splitlines()}
        self.assertIn("nln",tools)
        self.assertNotIn("ntn",tools)
        first=self.episode
        other=self.call("https://example.org/other").stdout
        self.assertNotEqual(url,other)
        other_blocks=next(self.root.glob("blocks-*"))
        untouched=other_blocks.read_bytes()
        db=self.root/"blocks"
        original=json.loads(db.read_text())
        changed=json.loads(db.read_text())
        changed[2]["paragraph"]["rich_text"][0]["plain_text"]="edited"
        changed.append(dict(id="f"*32,type="quote"))
        db.write_text(json.dumps(changed))
        (self.root/"lose-update").touch()
        self.call(URL,success=False)
        self.assertEqual(self.call("resume",first.name).stdout,url)
        self.assertEqual(json.loads(db.read_text()),original)
        self.assertEqual(self.count_asr(),2)
        self.assertEqual(self.call(URL,"--retranscribe","--republish").stdout,url)
        self.assertEqual(len(json.loads((self.root/"pages").read_text())),2)
        self.assertEqual(other_blocks.read_bytes(),untouched)
        self.assertIn("ASR revision: r2",db.read_text())
        self.assertEqual(self.count_asr(),3)

    def test_translation_and_audio_resume_by_url(self):
        (self.root/"short").touch()
        for tool in ["hymt","md2audio"]:
            (self.bin/tool).symlink_to(Path(__file__).with_name("fake_cli.py").resolve())
        def calls(tool):
            return [row for row in map(json.loads,(self.root/"calls").read_text().splitlines()) if row[0]==tool]

        zh=[URL,"--translate","zh","--no-notion"]
        (self.root/"lose-translation").touch()
        self.assertIn("incomplete translation", self.call(*zh, success=False).stderr)
        self.assertEqual(len(calls("hymt")),2)
        md=Path(self.call(*zh).stdout.strip())
        self.assertEqual(len(calls("hymt")),4)
        self.assertEqual(calls("md2audio"),[])
        self.assertEqual(self.call("--translate","zh",URL,"--no-notion","--stdout").stdout,(self.root/md).read_text())
        (self.root/"lose-audio").touch()
        self.call(*zh,"--audio",success=False)
        mp3=self.root/self.call(*zh,"--audio").stdout.strip()
        self.assertEqual(mp3.read_bytes(),b"fake mp3")
        audio=calls("md2audio")
        self.assertEqual(len(audio),2)
        script=Path(audio[-1][-1]).read_text()
        self.assertEqual(script,"**Voice1:** zh first line\n\n**Voice2:** zh second line\n\n**Voice1:** zh third line\n\n")
        config=Path(audio[-1][audio[-1].index("--speaker-config")+1]).read_text()
        self.assertIn("zh-CN-YunyangNeural",config)
        self.assertIn("zh-TW-HsiaoChenNeural",config)
        limited=[*zh,"--audio","--voice","TW_zh-TW-HsiaoChenNeural","--voice","zh-TW-HsiaoChenNeural"]
        def check_shortage():
            failure=self.call(*limited,success=False)
            for hint in ["2 speakers, 1 distinct voice", "--random-reuse", "--single-voice"]:
                self.assertIn(hint,failure.stderr)
        check_shortage()
        self.assertEqual(len(calls("md2audio")),2)
        self.call(*limited,"--single-voice")
        shared=calls("md2audio")[-1]
        shared_config=Path(shared[shared.index("--speaker-config")+1]).read_text()
        self.assertEqual(shared_config.count('voice = "zh-TW-HsiaoChenNeural"'),2)
        self.call(*limited,"--random-reuse")
        check_shortage()
        self.call(*limited,"--single-voice","--random-reuse",success=False)
        self.assertEqual(len(calls("hymt")),4)
        self.assertEqual(len(calls("md2audio")),3)
        (self.root/"lose-audio").touch()
        self.call(*zh,"--audio","--resynthesize",success=False)
        self.assertEqual(mp3.read_bytes(),b"fake mp3")
        self.call(*zh,"--audio")
        forced=calls("md2audio")[-2:]
        configs=[Path(row[row.index("--speaker-config")+1]) for row in forced]
        self.assertEqual(configs[0],configs[1])
        self.assertEqual(configs[0].parent.name,"a2")
        self.assertEqual((self.root/"audio-cache").read_text(),str(configs[0].parent/"cache"))
        self.call(*zh,"--retranslate")
        self.assertEqual(len(calls("hymt")),7)
        self.assertTrue(all("--no-cache" in row for row in calls("hymt")[-3:]))
        en=[URL,"--translate","en","--audio","--single-voice","--voice","EN_en-US-JennyNeural.mp3","--no-notion"]
        self.call(*en)
        audio=calls("md2audio")[-1]
        self.assertIn("en-US-JennyNeural",Path(audio[audio.index("--speaker-config")+1]).read_text())
        self.assertEqual(self.count_asr(),1)
        self.assertEqual(len(calls("yt-dlp")),2)
        self.env["PATH"]=""
        (self.root/f"{self.episode.name}.en.mp3").unlink()
        target=self.root/self.call(*en,"-o","again").stdout.strip()
        self.assertEqual(target.read_bytes(),b"fake mp3")

    def test_continue_second_part(self):
        (self.root/"long").touch()
        (self.root/"lose-second").touch()
        self.call(URL,"--no-notion",success=False)
        ep=self.episode
        status=json.loads(self.call("status",ep.name).stdout)
        self.assertEqual((status["saved_parts"], status["pending_parts"]), (1,[1]))
        first=(ep/"r1/part-0000/asr.raw.json").stat().st_mtime_ns
        self.call(URL,"--retry-unknown","--no-notion")
        self.assertEqual(self.count_asr(),3)
        self.assertEqual((ep/"r1/part-0000/asr.raw.json").stat().st_mtime_ns,first)
        segs=json.loads((ep/"r1/segments.json").read_text())
        self.assertEqual(segs[130]["start"], 54001/2)
        self.assertEqual(segs[130]["speaker"], "part2-speaker_0")

    def test_ambiguous_charge_and_revisions(self):
        (self.root/"lose-asr").touch()
        self.call(URL,"--no-notion",success=False)
        ep=self.episode
        self.assertIn("unknown ASR outcome",self.call("resume",ep.name,"--no-notion",success=False).stderr)
        self.assertEqual(self.count_asr(),1)
        self.call(URL,"--retry-unknown","--no-notion")
        raw=ep/"r1/part-0000/asr.raw.json"
        first=raw.read_bytes()
        self.assertEqual(self.count_asr(),2)
        self.call(URL,"--language","de","--no-notion",success=False)
        self.assertEqual(self.count_asr(),2)
        self.call(URL,"--language","de","--retranscribe","--no-notion")
        self.assertEqual(self.count_asr(),3)
        self.assertEqual(raw.read_bytes(),first)
        status=json.loads(self.call("status",ep.name).stdout)
        self.assertEqual(status["revision"],2)

    def test_compact_vs_granular_and_in_place_migration(self):
        (self.root/"monologue").touch()
        def plain(block):
            return "".join(r["plain_text"] for r in block[block["type"]]["rich_text"])

        url = self.call(URL, "--granular").stdout
        ep = self.episode
        granular_blocks = json.loads((self.root/"blocks").read_text())
        self.assertEqual(len(granular_blocks), 124)
        self.assertIn("Schema: granular-v1", plain(granular_blocks[0]))
        self.assertIn("Segments: 121 (S00001–S00121)", plain(granular_blocks[0]))
        self.assertIn("Schema: granular-v1", plain(granular_blocks[-1]))
        self.assertIn("Schema: compact-v1", (ep/"r1/transcript.original.md").read_text())
        self.assertIn("Schema: granular-v1", (self.root/f"{ep.name}.md").read_text())
        asr_fp_line = next(l for l in plain(granular_blocks[0]).splitlines() if l.startswith("ASR fingerprint: "))
        seg_fp_line = next(l for l in plain(granular_blocks[0]).splitlines() if l.startswith("Segments fingerprint: "))

        # Republish the same episode in default compact mode: reuses ASR and deletes surplus blocks in place.
        self.assertEqual(self.call(URL).stdout, url)
        self.assertEqual(self.count_asr(), 1)
        self.assertEqual(len(json.loads((self.root/"pages").read_text())), 1)
        compact_blocks = json.loads((self.root/"blocks").read_text())
        readback_blocks = json.loads((ep/"notion/blocks.json").read_text())
        self.assertEqual(compact_blocks, readback_blocks)
        self.assertEqual(len(compact_blocks), 19)
        self.assertLess(len(compact_blocks), len(granular_blocks) // 5)

        header = plain(compact_blocks[0])
        tail = plain(compact_blocks[-1])
        self.assertIn(asr_fp_line, header)
        self.assertIn("Schema: compact-v1", header)
        self.assertIn("Segments: 121 (S00001–S00121)", header)
        self.assertIn(seg_fp_line, header)
        self.assertEqual(plain(compact_blocks[1]), "Full transcript")
        self.assertEqual(
            tail,
            f"END OF TRANSCRIPT | Episode: {ep.name} | Revision: r1 | {asr_fp_line} | Schema: compact-v1 | Segments: 121 (S00001–S00121) | {seg_fp_line}",
        )

        # Verify contiguous ordered ranges and exact lossless spoken text across all compact blocks.
        expected_id = 1
        compact_words = []
        for row in compact_blocks[2:-1]:
            locator, body = plain(row).split("\n", 1)
            _, _, rng = locator.split(" | ")
            if "–" in rng:
                a, b = (int(x[1:]) for x in rng.split("–"))
            else:
                a = b = int(rng[1:])
            self.assertEqual(a, expected_id)
            self.assertLessEqual(a, b)
            expected_id = b + 1
            compact_words.extend(body.split())
        self.assertEqual(expected_id - 1, 121)

        segs = json.loads((ep/"r1/segments.json").read_text())
        canonical_words = [w for s in segs for w in s["text"].split()]
        self.assertEqual(compact_words, canonical_words)

        # Offline replay produces both views from cached raw JSON.
        self.env["PATH"] = ""
        compact_md = self.call("render", ep.name, "--stdout", "-o", "cmp").stdout
        granular_md = self.call("render", ep.name, "--granular", "--stdout", "-o", "grn").stdout
        self.assertLess(len(compact_md), len(granular_md))
        self.assertIn("END OF TRANSCRIPT | Episode:", compact_md)
        self.assertIn("END OF TRANSCRIPT | Episode:", granular_md)

    def test_native_chapters_index(self):
        (self.root / "short").touch()
        (self.root / "chapters").touch()
        def plain(block):
            return "".join(r["plain_text"] for r in block[block["type"]]["rich_text"])

        url = self.call(URL).stdout
        self.assertEqual(url, "https://notion.so/" + "0" * 32 + "\n")
        ep = self.episode
        meta = json.loads((ep / "metadata.json").read_text())
        self.assertEqual(len(meta["chapters"]), 3)

        expected_md = (
            "## Chapters\n\n"
            "- 00:00:00 Intro \\<1\\> (S00001–S00002)\n"
            "- 00:00:05 Main Discussion (S00003)\n"
            "- 00:00:20 Silent Outro\n\n"
            "## Full transcript\n\n"
        )
        self.assertIn(expected_md, (self.root / f"{ep.name}.md").read_text())
        self.assertIn(expected_md, (ep / "r1/transcript.original.md").read_text())

        blocks = json.loads((self.root / "blocks").read_text())
        readback = json.loads((ep / "notion/blocks.json").read_text())
        self.assertEqual(blocks, readback)
        self.assertEqual(len(blocks), 8)
        self.assertEqual((blocks[1]["type"], plain(blocks[1])), ("heading_2", "Chapters"))
        self.assertEqual(
            (blocks[2]["type"], plain(blocks[2])),
            (
                "paragraph",
                "- 00:00:00 Intro <1> (S00001–S00002)\n"
                "- 00:00:05 Main Discussion (S00003)\n"
                "- 00:00:20 Silent Outro",
            ),
        )
        self.assertEqual((blocks[3]["type"], plain(blocks[3])), ("heading_2", "Full transcript"))

        self.env["PATH"] = ""
        for extra in ([], ["--granular"]):
            rendered = self.call("render", ep.name, *extra, "--stdout", "-o", "replay").stdout
            self.assertIn(expected_md, rendered)

    def test_audio_event_only_speaker_excluded_from_tts(self):
        (self.root / "audio-events").touch()
        for tool in ["hymt", "md2audio"]:
            (self.bin / tool).symlink_to(Path(__file__).with_name("fake_cli.py").resolve())
        def calls(tool):
            return [row for row in map(json.loads, (self.root / "calls").read_text().splitlines()) if row[0] == tool]

        tight = [
            URL,
            "--translate", "zh",
            "--audio",
            "--voice", "zh-CN-YunyangNeural",
            "--voice", "zh-TW-HsiaoChenNeural",
            "--no-notion",
        ]
        mp3 = self.root / self.call(*tight).stdout.strip()
        self.assertEqual(mp3.read_bytes(), b"fake mp3")
        ep = self.episode

        zh_md = (self.root / f"{ep.name}.zh.md").read_text()
        for marker in ["S00001", "S00002", "S00003", "S00004", r"speaker\_2", "indistinct background chatter"]:
            self.assertIn(marker, zh_md)

        synth = calls("md2audio")[-1]
        dialogue = Path(synth[-1]).read_text()
        self.assertEqual(
            dialogue,
            "**Voice1:** zh first line\n\n"
            "**Voice2:** zh second line\n\n"
            "**Voice1:** zh [laughing] third line\n\n",
        )
        self.assertNotIn("indistinct background chatter", dialogue)
        self.assertNotIn("Voice3", dialogue)

        voices = Path(synth[synth.index("--speaker-config") + 1]).read_text()
        self.assertIn("Voice1", voices)
        self.assertIn("Voice2", voices)
        self.assertNotIn("Voice3", voices)

        one_voice = self.call(
            URL, "--translate", "zh", "--audio", "--voice", "zh-CN-YunyangNeural", "--no-notion",
            success=False,
        )
        self.assertIn("2 speakers, 1 distinct voice", one_voice.stderr)

    def test_speaker_mapping_render_notion_and_tts_reuse(self):
        (self.root / "split-speakers").touch()
        for tool in ["hymt", "md2audio"]:
            (self.bin / tool).symlink_to(Path(__file__).with_name("fake_cli.py").resolve())
        def calls(tool):
            return [row for row in map(json.loads, (self.root / "calls").read_text().splitlines()) if row[0] == tool]
        def plain(block):
            return "".join(r["plain_text"] for r in block[block["type"]]["rich_text"])

        # 1. Baseline translation without speakers.toml caches 4 hymt turns.
        self.call(URL, "--translate", "zh", "--no-notion")
        ep = self.episode
        self.assertEqual(self.count_asr(), 1)
        self.assertEqual(len(calls("hymt")), 4)
        orig_segments = (ep / "r1/segments.json").read_bytes()
        unmapped_md = (self.root / f"{ep.name}.md").read_text()
        self.assertNotIn("Speaker mapping:", unmapped_md)
        orig_asr_fp_line = next(
            l for l in unmapped_md.splitlines() if l.startswith("ASR fingerprint: ")
        )
        orig_seg_fp_line = next(
            l for l in unmapped_md.splitlines() if l.startswith("Segments fingerprint: ")
        )

        # 2. Place revision-bound r1/speakers.toml (auto-loaded) merging speaker_0 & speaker_2
        #    for TTS casting while keeping raw speaker boundaries in Markdown/Notion.
        auto_map = ep / "r1/speakers.toml"
        auto_map.write_text(
            f'episode = "{ep.name}"\n'
            'revision = "r1"\n\n'
            '[speakers.speaker_0]\n'
            'name = "John Greer"\n'
            'role = "host"\n'
            'voice = "zh-CN-YunxiNeural"\n'
            'evidence = "Introduces himself in S00001"\n\n'
            '[speakers.speaker_2]\n'
            'name = "John Greer"\n\n'
            '[speakers.speaker_1]\n'
            'name = "Eliezer Yudkowsky"\n'
            'role = "guest"\n'
        )

        # 3. Publish to Notion + synthesize audio with only 2 CLI voices:
        #    explicit YunxiNeural covers speaker_0 & speaker_2 as one shared slot,
        #    leaving 2 unvoiced slots (Eliezer, speaker_6) for the 2 CLI voices; 0 extra hymt calls!
        url = self.call(
            URL,
            "--translate", "zh",
            "--audio",
            "--voice", "zh-TW-HsiaoChenNeural",
            "--voice", "zh-CN-XiaoxiaoNeural",
        ).stdout
        self.assertEqual(url, "https://notion.so/" + "0" * 32 + "\n")
        self.assertEqual(self.count_asr(), 1)
        self.assertEqual(len(calls("hymt")), 4)
        self.assertEqual((ep / "r1/segments.json").read_bytes(), orig_segments)

        # Notion blocks & readback carry mapped labels, Speaker mapping header, and unchanged Source fingerprint.
        blocks = json.loads((self.root / "blocks").read_text())
        readback = json.loads((ep / "notion/blocks.json").read_text())
        self.assertEqual(blocks, readback)
        header = plain(blocks[0])
        self.assertIn("Speaker mapping: blake3:", header)
        self.assertIn(orig_asr_fp_line.rstrip(), header)
        self.assertIn(orig_seg_fp_line.rstrip(), header)
        self.assertEqual(
            plain(blocks[2]),
            "00:00:00 | John Greer (host; speaker_0) | S00001\nhost intro",
        )
        self.assertEqual(
            plain(blocks[3]),
            "00:00:03 | Eliezer Yudkowsky (guest; speaker_1) | S00002\nguest reply",
        )
        self.assertEqual(
            plain(blocks[4]),
            "00:00:06 | John Greer (speaker_2) | S00003\nhost followup",
        )
        self.assertEqual(
            plain(blocks[5]),
            "00:00:09 | speaker_6 | S00004–S00007\nmixed before question part one question part two mixed after",
        )

        # Translated Markdown has mapped display labels; TTS casts speaker_0 & speaker_2 to Voice1.
        zh_md = (self.root / f"{ep.name}.zh.md").read_text()
        self.assertIn(r"John Greer (host; speaker\_0)", zh_md)
        self.assertIn(r"Eliezer Yudkowsky (guest; speaker\_1)", zh_md)
        self.assertIn(r"John Greer (speaker\_2)", zh_md)

        synth = calls("md2audio")[-1]
        dialogue = Path(synth[-1]).read_text()
        self.assertEqual(
            dialogue,
            "**Voice1:** zh host intro\n\n"
            "**Voice2:** zh guest reply\n\n"
            "**Voice1:** zh host followup\n\n"
            "**Voice3:** zh mixed before question part one question part two mixed after\n\n",
        )
        voices = Path(synth[synth.index("--speaker-config") + 1]).read_text()
        self.assertIn('[speakers.Voice1]\nvoice = "zh-CN-YunxiNeural"', voices)
        self.assertIn('[speakers.Voice2]\nvoice = "zh-TW-HsiaoChenNeural"', voices)
        self.assertIn('[speakers.Voice3]\nvoice = "zh-CN-XiaoxiaoNeural"', voices)
        self.assertNotIn("Voice4", voices)

        # 4. Offline render parity (compact, granular, raw SRT/VTT) and explicit --speakers with [[overrides]].
        override_map = self.root / "override-speakers.toml"
        override_map.write_text(
            f'episode = "{ep.name}"\n'
            'revision = "r1"\n\n'
            '[speakers.speaker_0]\n'
            'name = "John Greer"\n\n'
            '[[overrides]]\n'
            'speaker = "speaker_6"\n'
            'start_segment = 5\n'
            'end_segment = 6\n'
            'name = "Audience Q1"\n'
            'role = "audience"\n'
        )
        saved_path = self.env["PATH"]
        self.env["PATH"] = ""
        mapped_md = (self.root / f"{ep.name}.md").read_text()
        replay1 = self.call("render", ep.name, "--stdout", "-o", "off1").stdout
        replay2 = self.call("render", ep.name, "--stdout", "-o", "off2").stdout
        self.assertEqual(replay1, mapped_md)
        self.assertEqual(replay2, mapped_md)

        granular = self.call("render", ep.name, "--granular", "--stdout", "-o", "off-grn").stdout
        self.assertIn(r"S00001 \[00:00:00.000\] John Greer (host; speaker\_0)", granular)
        self.assertIn("Speaker mapping: blake3:", granular)

        for fmt in ("srt", "vtt"):
            sub = self.call("render", ep.name, "--format", fmt, "--stdout", "-o", f"off-{fmt}").stdout
            self.assertIn("speaker_0: host intro", sub)
            self.assertIn("speaker_2: host followup", sub)
            self.assertNotIn("John Greer", sub)

        override_md = self.call(
            "render", ep.name, "--speakers", str(override_map), "--stdout", "-o", "off-ov"
        ).stdout
        self.assertIn(r"**00:00:09 | speaker\_6 | S00004**", override_md)
        self.assertIn(r"**00:00:11 | Audience Q1 (audience; speaker\_6) | S00005–S00006**", override_md)
        self.assertIn(r"**00:00:16 | speaker\_6 | S00007**", override_md)
        mapped_map_line = next(l for l in mapped_md.splitlines() if l.startswith("Speaker mapping: "))
        override_map_line = next(l for l in override_md.splitlines() if l.startswith("Speaker mapping: "))
        self.assertNotEqual(mapped_map_line, override_map_line)
        self.call(
            "render", ep.name, "--speakers", str(self.root / "missing.toml"),
            success=False,
        )

        # 5. Revision binding: reject stale r1 mapping against r2 (both pre-ASR and after --retranscribe).
        self.env["PATH"] = saved_path
        stale_pre = self.call(
            URL, "--retranscribe", "--speakers", str(auto_map), "--no-notion",
            success=False,
        )
        self.assertIn("revision mismatch", stale_pre.stderr)
        self.assertEqual(self.count_asr(), 1)

        self.call(URL, "--retranscribe", "--no-notion")
        self.assertEqual(self.count_asr(), 2)
        r2_md = (self.root / f"{ep.name}.md").read_text()
        self.assertNotIn("Speaker mapping:", r2_md)
        self.assertNotIn("John Greer", r2_md)

        stale_explicit = self.call(
            "render", ep.name, "--speakers", str(auto_map),
            success=False,
        )
        self.assertIn("revision mismatch", stale_explicit.stderr)

        (ep / "r2/speakers.toml").write_text(auto_map.read_text())
        stale_auto = self.call("render", ep.name, success=False)
        self.assertIn("revision mismatch", stale_auto.stderr)

        # Replaying r1 explicitly still loads r1/speakers.toml cleanly.
        r1_replay = self.call("render", ep.name, "--revision", "1", "--stdout", "-o", "r1-out").stdout
        self.assertEqual(r1_replay, mapped_md)

    def test_asr_fingerprint_distinguishes_independent_r1_and_view_invariance(self):
        def extract_header_field(md, key):
            prefix = f"{key}: "
            for line in md.splitlines():
                if line.startswith(prefix):
                    return line[len(prefix):].rstrip()
            raise AssertionError(f"missing header field {key}")

        def extract_body_chars(md):
            body = md.split("## Full transcript\n\n", 1)[1].split("\nEND OF TRANSCRIPT", 1)[0]
            paras = [p for p in body.strip().split("\n\n") if not p.startswith("**")]
            return "".join("".join(p.split()) for p in paras)

        data_a = self.root / "data-a"
        data_b = self.root / "data-b"

        (self.root / "asr-diff-a").touch()
        self.call("--data-dir", str(data_a), URL, "--no-notion", "-o", "out-a")
        self.assertEqual(self.count_asr(), 1)
        ep_a = next((data_a / "episodes").iterdir())
        segs_a_before = (ep_a / "r1/segments.json").read_bytes()
        compact_a = (self.root / "out-a" / f"{ep_a.name}.md").read_text()

        # View switches from cached ASR trigger 0 ElevenLabs calls and preserve both fingerprints & segments.
        granular_a = self.call(
            "--data-dir", str(data_a), "render", ep_a.name, "--granular", "--stdout", "-o", "out-a-grn"
        ).stdout
        compact_a_replay = self.call(
            "--data-dir", str(data_a), "render", ep_a.name, "--stdout", "-o", "out-a-cmp"
        ).stdout
        self.assertEqual(self.count_asr(), 1)
        self.assertEqual((ep_a / "r1/segments.json").read_bytes(), segs_a_before)
        self.assertEqual(compact_a_replay, compact_a)
        self.assertEqual(
            extract_header_field(compact_a, "ASR revision"),
            "r1",
        )
        self.assertEqual(
            extract_header_field(compact_a, "ASR fingerprint"),
            extract_header_field(granular_a, "ASR fingerprint"),
        )
        self.assertEqual(
            extract_header_field(compact_a, "Segments fingerprint"),
            extract_header_field(granular_a, "Segments fingerprint"),
        )
        self.assertEqual(extract_body_chars(compact_a), extract_body_chars(granular_a))
        self.assertIn("Don't detect it,", compact_a)
        self.assertIn("你好，世界！", compact_a)

        # Independent data dir with distinct raw ASR response also gets r1, but distinct ASR fingerprint.
        (self.root / "asr-diff-a").unlink()
        (self.root / "asr-diff-b").touch()
        self.call("--data-dir", str(data_b), URL, "--no-notion", "-o", "out-b")
        self.assertEqual(self.count_asr(), 2)
        ep_b = next((data_b / "episodes").iterdir())
        compact_b = (self.root / "out-b" / f"{ep_b.name}.md").read_text()

        self.assertEqual(extract_header_field(compact_b, "ASR revision"), "r1")
        self.assertNotEqual(
            extract_header_field(compact_a, "ASR fingerprint"),
            extract_header_field(compact_b, "ASR fingerprint"),
        )
        self.assertNotEqual(
            extract_header_field(compact_a, "Segments fingerprint"),
            extract_header_field(compact_b, "Segments fingerprint"),
        )

if __name__ == "__main__":
    unittest.main()
