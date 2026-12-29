import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

APP = Path(sys.argv.pop(1)).resolve()
URL = "https://example.org/p"
EXPORT_STEM = "＜Talk＞_id⧸1"
BENCHMARK = Path(__file__).resolve().parents[1] / "benchmarks"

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
        self.env = {k: os.environ[k] for k in ["TMPDIR","TMP","TEMP"] if k in os.environ}
        self.env.update(HOME=tmp.name, PATH=str(self.bin), MOCK_ROOT=tmp.name)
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

    def test_strict_edge_verification_and_cached_resume(self):
        import hashlib
        import time

        for tool in ("hymt", "md2audio"):
            (self.bin/tool).symlink_to(Path(__file__).with_name("fake_cli.py").resolve())

        def calls():
            return [json.loads(row) for row in (self.root/"calls").read_text().splitlines()]

        args = (URL, "--no-notion", "--translate", "zh", "--audio", "--single-voice")
        ordinary = self.root / self.call(*args).stdout.strip()
        old_bytes = ordinary.read_bytes()
        translation = self.episode/"r1/translations/zh/t1/transcript.md"
        old_translation = translation.read_bytes()
        config = self.root/"verification.toml"
        config.write_text("free_account_confirmed=true\n")
        opts = (*args, "--verify-edge", "--verification-config", config)
        control = self.root/"edge-mock-status"
        deadline = int(time.time()) + 900
        control.write_text(json.dumps(dict(status="deferred", resume_after_unix=deadline + .5)))
        offset = len(calls())
        result = self.call(*opts, success=False)
        self.assertEqual(result.returncode, 4)
        self.assertIn(f"Unix time {deadline + 1}", result.stderr)
        self.assertNotIn("PRIVATE_ASR_DIFF", result.stderr)
        self.assertEqual([row[1] for row in calls()[offset:]], ["capabilities", "synth"])
        request, = self.episode.glob("r1/translations/zh/t1/edge-verified-*/request.json")
        resume = ("resume-edge-verification", request)
        cache = request.parent
        self.assertEqual(cache.stat().st_mode & 0o777, 0o700)
        report = cache/"verification-report.json"
        deferred = report.read_bytes()
        self.assertFalse((cache/"verified.mp3").exists())
        self.assertEqual(self.call(*resume, success=False).returncode, 4)
        self.assertEqual(len(calls()), offset + 2)

        control.unlink()
        result = self.call(*resume, "--verify-offline")
        verified = self.root / result.stdout.strip()
        self.assertIn(".audio-edge-verified-", verified.name)
        self.assertIn("1/1 segments ASR-consistent. Recorded ASR uploads 0", result.stderr)
        self.assertEqual(ordinary.read_bytes(), old_bytes)
        self.assertEqual(translation.read_bytes(), old_translation)
        self.assertEqual(next(cache.glob("report-*.json")).read_bytes(), deferred)
        data = json.loads(report.read_text())
        self.assertEqual(data["input_file_sha256"], hashlib.sha256((cache/"speech.md").read_bytes()).hexdigest())
        self.assertEqual(data["output"]["sha256"], hashlib.sha256(verified.read_bytes()).hexdigest())

        offset = len(calls())
        self.assertEqual(self.root / self.call(*resume).stdout.strip(), verified)
        self.assertEqual([row[:2] for row in calls()[offset:]], [
            ["md2audio", "capabilities"], ["md2audio", "verify-report"],
        ])
        for path in (cache/"speech.md", cache/"verified.mp3", report, verified):
            with self.subTest(path=path.name):
                saved = path.read_bytes()
                path.write_bytes(saved + b"tampered")
                self.call(*resume, success=False)
                self.assertEqual(path.read_bytes(), saved + b"tampered")
                path.write_bytes(saved)
        (self.root/"edge-wrong-result").touch()
        self.assertIn("result bindings", self.call(*resume, success=False).stderr)
        (self.root/"edge-wrong-result").unlink()
        (self.root/"edge-wrong-policy").touch()
        self.assertIn("required report schema and policy", self.call(*resume, success=False).stderr)
        self.assertTrue(all(row[:2] in (["md2audio", "capabilities"], ["md2audio", "verify-report"])
                            for row in calls()[offset:]))

    def test_strict_edge_requires_offline_validator(self):
        for tool in ("hymt", "md2audio"):
            (self.bin/tool).symlink_to(Path(__file__).with_name("fake_cli.py").resolve())
        config = self.root/"verification.toml"
        config.touch()
        args = (URL, "--no-notion", "--translate", "zh", "--audio", "--verify-edge",
                "--verification-config", config)
        (self.root/"reject-edge-validator").touch()
        result = self.call(*args, "--verify-offline", success=False)
        self.assertIn("verify-report rejected", result.stderr)
        self.assertFalse(list(self.root.glob("*.mp3")))
        self.assertFalse(list(self.episode.rglob("verified-report.sha256.json")))
        self.assertEqual(self.count_asr(), 1)

    def test_local_audio_snapshot_and_offline_preview(self):
        original = self.root / "My audio.WAV"
        original.write_bytes(b"local source audio")
        preview = json.loads(self.call("ingest", "--audio-file", original, "--asr-preview").stdout)
        self.assertGreater(preview["remaining_billable_seconds"], 0)
        ep = self.episode
        self.assertFalse((ep/"revision.json").exists())
        self.call("ingest", "--audio-file", original, "--no-notion")
        audio = json.loads((ep/"audio.json").read_text())
        cached = ep / audio["file"]
        self.assertEqual(cached.read_bytes(), original.read_bytes())
        same = self.root / "Same bytes.ogg"
        same.write_bytes(original.read_bytes())
        original.write_bytes(b"edited audio")
        self.call("ingest", "--audio-file", same, "--no-notion")
        self.assertEqual(len(list(ep.parent.iterdir())), 1)
        self.assertEqual(cached.read_bytes(), same.read_bytes())
        self.assertEqual(self.count_asr(), 1)
        calls = [json.loads(line) for line in (self.root/"calls").read_text().splitlines()]
        self.assertFalse(any(row[0] in ("yt-dlp", "ntn") for row in calls))
        cached.write_bytes(b"corrupt")
        self.assertIn("checksum mismatch", self.call("ingest", "--audio-file", same, success=False).stderr)
        self.assertEqual(cached.read_bytes(), b"corrupt")

    def test_dubbing_self_references_and_verified_mock_cli(self):
        import hashlib
        import re
        import shutil

        source = self.root / "Source.wav"
        ffmpeg = shutil.which("ffmpeg")
        subprocess.run([ffmpeg, "-v", "error", "-f", "lavfi", "-i",
            r"aevalsrc=if(between(t\,4\,8)\,0\,0.1*sin(2*PI*(440+100*gte(t\,8))*t)):s=24000:d=12",
            "-c:a", "pcm_s16le", source], check=True)
        subprocess.run([ffmpeg, "-v", "error", "-i", source, self.root / "tts.mp3"], check=True)
        for name in ("ffmpeg", "ffprobe"):
            (self.bin / name).unlink()
            (self.bin / name).symlink_to(shutil.which(name))
        for name in ("hymt", "md2audio"):
            (self.bin / name).symlink_to(Path(__file__).with_name("fake_cli.py").resolve())
        opts = ("ingest", "--audio-file", source, "--no-notion")
        asr = self.root / "dubbing-asr.json"
        words = [dict(text="你好，世界。", start=0.2, end=3.8, type="word", speaker_id="speaker_0"),
                 dict(text=" ", type="spacing"),
                 dict(text="This is the answer.", start=8.2, end=11.8, type="word", speaker_id="speaker_0")]
        asr.write_text(json.dumps({"text": "你好，世界。 This is the answer.", "words": words}))
        self.call(*opts)
        ep = self.episode
        original = ep / "r1" / "transcript.original.md"
        raw = ep / "r1" / "part-0000" / "asr.raw.json"
        retained = (original.read_bytes(), raw.read_bytes())
        dub = ("dub", ep.name, "--target", "zh", "--authorization-ref", "synthetic-flite-fixture",
               "--icl-chunk", "c000002")
        prepared = self.call(*dub)
        manifest = Path(prepared.stdout.strip())
        evidence = json.loads(manifest.read_text())
        review = re.search(r"Review SHA-256 ([0-9a-f]{64})", prepared.stderr)[1]
        self.assertEqual(review, hashlib.sha256(manifest.read_bytes()).hexdigest())
        self.assertEqual([(c["start_sample"], c["end_sample"]) for c in evidence["chunks"]],
                         [(4800, 91200), (196800, 283200)])
        self.assertEqual([w["index"] for c in evidence["chunks"] for w in c["words"]], [0, 2])
        self.assertFalse((self.root / "hymt-inputs").exists())
        self.assertIn("approval does not match", self.call(*dub, "--approve-review", "bad", success=False).stderr)
        approved = (*dub, "--approve-review", review)
        version = self.root / "hymt-version"
        version.write_text("0.1.0")
        plan = json.loads(Path(self.call(*approved).stdout.strip()).read_text())
        self.assertEqual(["xvector", "icl"], [c["reference"]["mode"] for c in plan["segments"]])
        self.assertEqual("This is the answer.", plan["segments"][1]["reference"]["text"])
        self.assertNotIn("text", plan["segments"][0]["reference"])
        version.write_text("0.2.0")
        self.assertEqual([c["text"] for c in plan["segments"]], ["zh 你好，世界。", "zh This is the answer."])
        provider = self.root / "provider.toml"
        provider.touch()
        (self.root / "lose-dubbing").touch()
        self.call(*approved, "--provider-config", provider, success=False)
        self.assertFalse(list(manifest.parent.glob("*.mp3")))
        result = Path(self.call(*approved, "--provider-config", provider).stdout.strip())
        self.assertIn(".hymt-v0.1.0.synthetic-dub-", result.name)
        self.assertEqual(result.read_bytes(), (self.root / "tts.mp3").read_bytes())
        (self.root / "lose-dubbing").touch()
        self.assertEqual(Path(self.call(*approved, "--provider-config", provider).stdout.strip()), result)
        self.assertTrue((self.root / "lose-dubbing").exists())
        provider.write_text("# changed provider configuration")
        self.call(*approved, "--provider-config", provider, success=False)
        variant = Path(self.call(*approved, "--provider-config", provider).stdout.strip())
        self.assertNotEqual(variant, result)
        self.assertEqual(variant.read_bytes(), result.read_bytes())
        self.assertEqual(len((self.root / "hymt-inputs").read_text().splitlines()), 2)
        self.assertEqual((original.read_bytes(), raw.read_bytes()), retained)
        self.assertEqual(self.count_asr(), 1)

        before = (self.root / "calls").read_bytes()
        speakers = ("speaker-references", ep.name, "--revision", "1",
                    "--authorization-ref", "synthetic-flite-fixture")
        ref_report = Path(self.call(*speakers).stdout.strip())
        self.assertEqual(ref_report.parent.parent, ep/"r1"/"speaker-references")
        speaker_evidence = json.loads(ref_report.read_text())
        self.assertEqual(speaker_evidence["schema"], "speaker-references-v1")
        speaker, = speaker_evidence["speakers"]
        self.assertEqual(speaker["voice"], "Voice1")
        self.assertEqual(speaker["source_words"], 2)
        self.assertEqual(speaker["candidate_chunks"], ["c000001", "c000002"])
        self.assertEqual([c["sha256"] for c in speaker_evidence["chunks"]], [c["sha256"] for c in evidence["chunks"]])
        self.assertEqual(Path(self.call(*speakers).stdout.strip()), ref_report)
        self.assertEqual((self.root / "calls").read_bytes(), before)

        words[0].pop("speaker_id")
        words[2]["speaker_id"] = "speaker_9"
        asr.write_text(json.dumps({"text": "你好，世界。 This is the answer.", "words": words}))
        self.call(*opts, "--retranscribe")
        evidence2 = json.loads(Path(self.call(*dub).stdout.strip()).read_text())
        self.assertEqual([c["sha256"] for c in evidence["chunks"]], [c["sha256"] for c in evidence2["chunks"]])
        self.assertEqual((original.read_bytes(), raw.read_bytes()), retained)

    def test_dubbing_review_attests_native_aac_and_opus_and_exact_pcm16_wire(self):
        import hashlib
        import shutil

        ffmpeg = shutil.which("ffmpeg")
        for name in ("ffmpeg", "ffprobe"):
            (self.bin / name).unlink()
            (self.bin / name).symlink_to(shutil.which(name))
        (self.bin / "hymt").symlink_to(Path(__file__).with_name("fake_cli.py").resolve())
        word = dict(text="Authorized synthetic audio.", start=1.123, end=4.456, type="word")
        (self.root / "dubbing-asr.json").write_text(json.dumps({"text": word["text"], "words": [word]}))

        def decode(source, codec, container):
            return subprocess.check_output([ffmpeg, "-v", "error", "-i", source,
                "-map", "0:a:0", "-c:a", codec, "-f", container, "pipe:1"])

        for ext, codec, rate in (("m4a", "aac", 24000), ("webm", "libopus", 48000)):
            with self.subTest(codec=codec):
                source = self.root / f"source.{ext}"
                data = self.root / ext
                signal = f"aevalsrc=0.1*sin(2*PI*440*t)|0.2*sin(2*PI*550*t):s={rate}:d=6"
                subprocess.run([ffmpeg, "-v", "error", "-f", "lavfi", "-i", signal,
                    "-c:a", codec, source], check=True)
                original = source.read_bytes()
                self.call("--data-dir", data, "ingest", "--audio-file", source, "--no-notion")
                ep = next((data / "episodes").iterdir())
                args = ("--data-dir", data, "dub", ep.name, "--target", "en",
                        "--authorization-ref", "synthetic-codec-fixture")
                manifest = Path(self.call(*args).stdout.strip())
                review = hashlib.sha256(manifest.read_bytes()).hexdigest()
                evidence = json.loads(manifest.read_text())
                chunk, = evidence["chunks"]
                wire = chunk["wire"]
                native_path = manifest.parent / chunk["audio_path"]
                wire_path = manifest.parent / wire["audio_path"]
                self.assertNotEqual(native_path, wire_path)
                start, end = (round(word[k] * rate) for k in ("start", "end"))
                self.assertEqual((chunk["start_sample"], chunk["end_sample"], wire["frames"]),
                                 (start, end, end - start))
                self.assertEqual((evidence["sample_rate"], evidence["channels"]), (rate, 2))
                self.assertEqual(wire["codec"], "pcm_s16le")
                self.assertEqual(decode(native_path, "pcm_f32le", "f32le"),
                                 decode(source, "pcm_f32le", "f32le")[start * 8:end * 8])
                self.assertEqual(decode(wire_path, "pcm_s16le", "s16le"),
                                 decode(source, "pcm_s16le", "s16le")[start * 4:end * 4])
                for path, digest in ((native_path, chunk["sha256"]), (wire_path, wire["sha256"])):
                    self.assertEqual(hashlib.sha256(path.read_bytes()).hexdigest(), digest)
                approved = (*args, "--approve-review", review)
                plan = json.loads(Path(self.call(*approved).stdout.strip()).read_text())
                ref = plan["segments"][0]["reference"]
                self.assertEqual((ref["audio_path"], ref["sha256"]), (wire["audio_path"], wire["sha256"]))
                with wire_path.open("ab") as out:
                    out.write(b"edited")
                self.assertIn("saved reference checksum mismatch", self.call(*approved, success=False).stderr)
                cached = ep / json.loads((ep / "audio.json").read_text())["file"]
                self.assertEqual(cached.read_bytes(), original)
        self.assertEqual(self.count_asr(), 2)

    def test_provider_alias_cli_reuses_exact_all_external_edition(self):
        import tomllib

        for name in ("hymt", "md2audio"):
            (self.bin / name).symlink_to(Path(__file__).with_name("fake_cli.py").resolve())
        words = [dict(text="First.", start=0.2, end=0.5, type="word", speaker_id="speaker_0"),
                 dict(text=" ", type="spacing"),
                 dict(text="Second.", start=0.8, end=1.4, type="word", speaker_id="speaker_1")]
        (self.root / "dubbing-asr.json").write_text(json.dumps({"text": "First. Second.", "words": words}))
        self.call(URL, "--no-notion")
        providers = self.root / "providers.toml"
        private_comment = "fixture-provider-comment-not-for-the-cache"
        providers.write_text(
            f"# {private_comment}\nschema_version = 2\n[providers.preset]\nprofile='preset'\n"
            "base_url='http://127.0.0.1:1'\nmodel='synthetic-preset'\nmodel_revision='v1'\n")
        aliases = self.root / "aliases.toml"
        aliases.write_text(
            "schema_version = 2\n[speakers.Host]\nprovider='preset'\nvoice='host'\n"
            "[speakers.Guest]\nprovider='preset'\nvoice='guest'\n")
        command = ("resume", self.episode.name, "--translate", "zh", "--audio", "--no-notion",
                   "--tts-provider-config", providers, "--tts-voice-catalog", aliases,
                   "--voice-alias", "Host", "--voice-alias", "Guest")
        result = self.call(*command)
        self.assertNotIn(private_comment, result.stdout + result.stderr)
        self.assertFalse(list(self.episode.rglob("providers.toml")))
        calls = self.root / "calls"
        stages = [row for row in map(json.loads, calls.read_text().splitlines()) if row[0] == "md2audio"]
        self.assertEqual([r[1] for r in stages], ["capabilities", "voices", "plan", "synth"])
        config = Path(stages[-1][stages[-1].index("--speaker-config") + 1])
        self.assertEqual(tomllib.loads(config.read_text())["speakers"], {
            "Voice1":{"provider":"preset", "voice":"host"},
            "Voice2":{"provider":"preset", "voice":"guest"},
        })
        before = calls.read_bytes()
        self.assertNotIn(private_comment.encode(), before)
        self.call(*command)
        self.assertEqual(calls.read_bytes(), before)
        self.assertEqual(self.count_asr(), 1)

    def test_speaker_reference_opt_in_precedes_source_cleanup_and_prunes_expired_bundles(self):
        import hashlib
        import shutil
        import time
        import wave

        for name in ("ffmpeg", "ffprobe"):
            (self.bin / name).unlink()
            (self.bin / name).symlink_to(shutil.which(name))
        config = self.root / "policy.toml"
        config.write_text("retain_audio = false\nspeaker_reference_retention_days = 1\n")
        fixture = self.root / "dubbing-asr.json"
        fixture.write_text(json.dumps({
            "text": "Recorded speech.",
            "words": [{"text": "Recorded speech.", "start": 0.25, "end": 3.25,
                       "type": "word", "speaker_id": "speaker_0"}],
        }))

        def make_input(name, hz):
            path = self.root / name
            subprocess.run([shutil.which("ffmpeg"), "-v", "error", "-f", "lavfi", "-i",
                            f"sine=duration=4:sample_rate=24000:frequency={hz}",
                            "-c:a", "pcm_s16le", path], check=True)
            return path

        source = make_input("authorized.wav", 440)
        original = source.read_bytes()
        ingest = ("--config", config, "ingest", "--no-notion", "--audio-file", source)
        result = self.call(*ingest, "--speaker-reference-authorization-ref", "fixture-approval")
        ep = self.episode
        rev = ep / "r1"
        raw, = rev.glob("part-*/asr.raw.json")
        raw_bytes = raw.read_bytes()
        archive = ep / json.loads((ep / "audio.json").read_text())["file"]
        self.assertEqual(source.read_bytes(), original)
        self.assertFalse(archive.exists())
        manifest, = rev.glob("speaker-references/*/source-evidence-*.json")
        self.assertIn(str(manifest), result.stderr)
        reference = json.loads(manifest.read_text())["chunks"][0]
        clip = manifest.parent / reference["audio_path"]
        digest = hashlib.sha256(clip.read_bytes()).hexdigest()
        self.assertEqual(digest, reference["sha256"])
        self.assertEqual([reference["start_sample"], reference["end_sample"]], [6000, 78000])
        with wave.open(str(clip)) as wav:
            self.assertEqual((wav.getnframes(), wav.getframerate()), (72_000, 24_000))

        unrelated = rev / "dubbing"
        unrelated.mkdir()
        (unrelated / "keep").write_text("separate edition evidence")
        prune = ("speaker-references", ep.name, "--revision", "1", "--prune")
        self.assertIn("set speaker_reference_retention_days", self.call(*prune, success=False).stderr)
        self.assertIn("Removed 0", self.call("--config", config, *prune).stdout)
        self.assertEqual(hashlib.sha256(clip.read_bytes()).hexdigest(), digest)
        symlink = manifest.parent.parent / ("a" * 64)
        symlink.symlink_to(unrelated, target_is_directory=True)
        expired = time.time() - 2 * 86_400
        os.utime(manifest.parent, (expired, expired))
        self.assertIn("Removed 1", self.call("--config", config, *prune).stdout)
        self.assertFalse(manifest.exists())
        self.assertTrue(symlink.is_symlink())
        self.assertTrue((unrelated / "keep").is_file())
        self.assertEqual(raw.read_bytes(), raw_bytes)
        self.assertEqual(source.read_bytes(), original)

        plain = make_input("ordinary.wav", 550)
        self.call("--config", config, "ingest", "--audio-file", plain, "--no-notion")
        other, = [candidate for candidate in ep.parent.iterdir() if candidate != ep]
        other_audio = json.loads((other / "audio.json").read_text())
        self.assertFalse((other / other_audio["file"]).exists())
        self.assertFalse((other / "r1" / "speaker-references").exists())
        self.assertTrue(plain.is_file())
        self.assertEqual(self.count_asr(), 2)
        tools = [json.loads(row)[0] for row in (self.root / "calls").read_text().splitlines()]
        self.assertFalse(set(tools) & {"hymt", "md2audio", "ntn", "yt-dlp"})

    def test_native_settings_validate_and_preserve_legacy_replay(self):
        self.call(URL, "--no-notion")
        ep = self.episode
        self.assertNotIn("native", json.loads((ep/"r1/plan.json").read_text())["settings"])
        old_md = (ep/"r1/transcript.original.md").read_bytes()
        args = ["--language", "en", "--num-speakers", "2", "--numbers-format", "words", "--seed", "27",
                "--temperature", "0.3", "--secondary-language-code", "zh", "--secondary-language-code", "es"]
        changed = self.call(URL, "--no-notion", *args, success=False)
        self.assertIn("--retranscribe", changed.stderr)
        preview = json.loads(self.call(URL, "--retranscribe", "--asr-preview", *args).stdout)
        self.assertEqual(preview["settings"]["native"]["secondary_language_codes"], ["zh", "es"])
        self.assertEqual(preview["remaining_billable_seconds"], preview["duration_seconds"])
        self.assertEqual(json.loads((ep/"revision.json").read_text()), 1)
        self.assertFalse((ep/"r2/plan.json").exists())
        for extra in (("--num-speakers","33"), ("--diarization-threshold","0.5"),
                      ("--temperature","NaN"), ("--seed","2147483648"),
                      ("--model","scribe_v2","--numbers-format","words"),
                      ("--language","en","--secondary-language-code","eng"),
                      ("--language","en","--secondary-language-code","zz"),
                      ("--secondary-language-code","fr"), ("--multi-channel","6")):
            self.call(URL, "--no-notion", "--retranscribe", *extra, success=False)
            self.assertFalse((ep/"r2/plan.json").exists())
        self.assertEqual(self.count_asr(), 1)
        self.call(URL, "--no-notion", "--retranscribe", *args)
        calls = [json.loads(line) for line in (self.root/"calls").read_text().splitlines()]
        paid = [row for row in calls if row[:3] == ["elevenlabs","speech-to-text","convert"]
                and "--dry-run" not in row]
        for flag, wanted in (("--num-speakers",["2"]), ("--numbers-format",["words"]), ("--seed",["27"]),
                             ("--temperature",["0.3"]), ("--secondary-language-codes", ["zh", "es"])):
            self.assertEqual([paid[-1][i+1] for i,v in enumerate(paid[-1]) if v == flag], wanted)
            self.assertNotIn(flag, paid[0])
        self.env["PATH"] = ""
        self.call("render", ep.name, "--revision", "1")
        self.assertEqual((ep/"r1/transcript.original.md").read_bytes(), old_md)
        self.assertEqual(self.count_asr(), 2)

    def test_contextual_keyterms_are_deterministic_bounded_and_billable(self):
        (self.root/"metadata-fixture.json").write_text(json.dumps({
            "title": "ＮＬＰ and Xiaoming Wang", "description": "讨论语音识别与 OpenAI\n" + "Z" * 30_000,
            "tags": ["NLP", "OpenAI", "OpenAI", 42, "X" * 5000],
            "chapters": [{"start_time":0,"end_time":12,"title":"Neural Codec"}],
        }))
        glossary = self.root/"terms.txt"
        glossary.write_text("NLP\nOpenAI\nOPENAI\n语音识别\nNeural Codec\nUnrelated Galaxy\n<X>\n")
        opts = ["--context-keyterms", "--keyterm-glossary", str(glossary), "--keyterm-limit", "5"]
        plan = json.loads(self.call(URL, "--asr-preview", *opts).stdout)
        self.assertEqual(plan, json.loads(self.call(URL, "--asr-preview", *opts).stdout))
        terms = plan["settings"]["keyterms"]
        self.assertEqual(len(terms), 5)
        self.assertEqual({term.lower() for term in terms},
                         {"nlp", "openai", "语音识别", "neural codec", "xiaoming wang"})
        self.assertTrue(any("glossary:" in source
                            for term in plan["settings"]["keyterm_origins"] for source in term["sources"]))
        self.assertAlmostEqual(plan["remaining_billable_seconds"], 1.2 * plan["remaining_audio_seconds"])
        self.assertEqual(self.count_asr(), 0)
        self.assertFalse((self.episode/"revision.json").is_file())
        self.call(URL, "--no-notion", *opts)
        self.assertEqual(self.count_asr(), 1)
        self.call(URL, "--no-notion", *opts)
        glossary.write_text(glossary.read_text() + "Xiaoming Wang\n")
        self.assertIn("--retranscribe", self.call(URL, "--no-notion", *opts, success=False).stderr)
        glossary.write_bytes(bytes(262145))
        self.assertIn("256 KiB", self.call(URL, "--asr-preview", "--retranscribe", *opts, success=False).stderr)
        preview = json.loads(self.call(URL, "--asr-preview", "--retranscribe", "--keyterms", "Manual", *opts).stdout)
        self.assertEqual(preview["settings"]["keyterm_origins"], [{"term": "Manual", "sources": ["cli"]}])
        self.assertIn("supported Scribe batch model", self.call(URL, "--asr-preview", "--retranscribe",
            "--model", "scribe_v1", "--context-keyterms", success=False).stderr)
        self.assertEqual(self.count_asr(), 1)

    def test_contextual_terms_ignore_url_and_cross_separator_tokens(self):
        (self.root/"metadata-fixture.json").write_text(json.dumps({
            "title":"An Interview | Alice Smith",
            "description":"Project https://example.org/QA4W?token=ARC8 Project\n"
                          "Read [www.example.org/XTP8] and email Creator@Example.NET",
            "tags":["https://example.org/KB5C", "NLP"],
        }))
        glossary = self.root/"terms.txt"
        glossary.write_text("ARC8\nQA4W\nXTP8\nKB5C\nInterview Alice\nAlice Smith\n")
        opt = json.loads(self.call(URL, "--asr-preview", "--context-keyterms",
                                   "--keyterm-glossary", str(glossary)).stdout)
        self.assertEqual(set(opt["settings"]["keyterms"]), {"Alice Smith", "NLP", "An Interview"})
        self.assertEqual(self.count_asr(), 0)

    def test_true_channel_cost_and_overlapping_word_timelines(self):
        import shutil
        source = self.root/"input.m4a"
        subprocess.run(["ffmpeg", "-v", "error", "-f", "lavfi", "-i", "sine=frequency=440:duration=3",
                        "-f", "lavfi", "-i", "sine=frequency=530:duration=3",
                        "-filter_complex", "amerge=inputs=2", "-c:a", "aac", source], check=True)
        tool = self.bin/"ffprobe"
        tool.unlink()
        tool.symlink_to(shutil.which("ffprobe"))
        args = ["--multi-channel", "2"]
        preview = json.loads(self.call(URL, *args, "--asr-preview").stdout)
        self.assertEqual(preview["remaining_billable_seconds"], preview["duration_seconds"] * 2)
        self.call(URL, "--multi-channel", "3", "--no-notion", success=False)
        self.assertFalse((self.episode/"r1/plan.json").exists())
        self.call(URL, *args, "--no-notion")
        req = json.loads((self.episode/"r1/part-0000/request.json").read_text())
        self.assertIs(req["diarize"], False)
        call = [json.loads(line) for line in (self.root/"calls").read_text().splitlines()
                if '"--multichannel-output-style"' in line][-1]
        self.assertEqual(call[call.index("--multichannel-output-style")+1], "combined")
        raw = self.episode/"r1/part-0000/asr.raw.json"
        raw_before = raw.read_bytes()
        s1,s2 = json.loads((self.episode/"r1/segments.json").read_text())
        self.assertEqual((s1["speaker"], s2["speaker"]), ("channel_0", "channel_1"))
        self.assertLess(s2["start"], s1["end"])
        self.assertEqual((s1["start"], s2["end"]), (0.1, 2.2))
        (self.root/"bad-channel").touch()
        self.call(URL, *args, "--no-notion", "--retranscribe", success=False)
        self.assertFalse((self.episode/"r2/part-0000/asr.raw.json").exists())
        self.assertTrue((self.episode/"r2/part-0000/response.partial").exists())
        self.env["PATH"] = ""
        self.call("render", self.episode.name, "--revision", "1", "--format", "vtt")
        self.assertEqual(raw.read_bytes(), raw_before)
        self.assertIn("00:00:00.500 --> 00:00:02.200", (self.root/f"{EXPORT_STEM}.vtt").read_text())
        self.assertEqual(self.count_asr(), 2)
    def test_cached_voice_swap_only_changes_the_exact_voice_pair(self):
        for name in ("hymt", "md2audio"):
            (self.bin/name).symlink_to(Path(__file__).with_name("fake_cli.py").resolve())
        (self.root/"audio-events").touch()
        (self.root/"hymt-version").write_text("0.1.0")
        args = ["--translate", "zh", "--audio", "--no-notion"]
        old = ["--voice", "zh-TW-HsiaoChenNeural", "--voice", "zh-CN-YunyangNeural"]
        original = self.root / self.call(URL, *args, *old).stdout.strip()
        self.assertRegex(original.name, r"\.zh\.r1-t1-[a-f0-9]{12}\.audio-[a-f0-9]{12}\.hymt-v0\.1\.0\.mp3$")
        mp3 = original.read_bytes()
        episode = self.episode
        next(episode.glob("download/*.m4a")).unlink()
        for name in ("hymt", "elevenlabs", "yt-dlp", "ntn"):
            (self.bin/name).unlink()
        out = self.call(URL, *args, "--swap-voices")
        swapped = self.root / out.stdout.strip()
        self.assertEqual(swapped.name.split(".audio-")[0], original.name.split(".audio-")[0])
        self.assertRegex(swapped.name, r"\.audio-[a-f0-9]{12}\.swapped\.hymt-v0\.1\.0\.mp3$")
        self.assertEqual(original.read_bytes(), mp3)
        self.assertEqual(swapped.read_bytes(), mp3)
        calls = [json.loads(line) for line in (self.root/"calls").read_text().splitlines()]
        base, alternate = [row for row in calls if row[0] == "md2audio"]
        self.assertEqual(Path(base[-1]).read_bytes(), Path(alternate[-1]).read_bytes())
        self.assertNotIn("background chatter", Path(alternate[-1]).read_text())
        self.assertIn("**Voice2:**", Path(alternate[-1]).read_text())
        voices = Path(alternate[alternate.index("--speaker-config")+1]).read_text()
        self.assertIn('[speakers.Voice1]\nvoice = "zh-CN-YunyangNeural"', voices)
        self.assertIn('[speakers.Voice2]\nvoice = "zh-TW-HsiaoChenNeural"', voices)
        active = episode/"r1/translations/zh/t1/active-casting.json"
        active.unlink()  # Audio rendered by a release before casting receipts.
        (self.bin/"md2audio").unlink()
        self.call(URL, *args, "--swap-voices", *old)
        self.call(URL, *args, "--swap-voices")
        self.assertIn("two distinct", self.call(URL, *args, "--swap-voices",
            "--voice", "zh-CN-YunyangNeural", "--voice", "zh-CN-YunyangNeural", success=False).stderr)
        self.assertIn("no cached episode", self.call("https://example.org/other", *args,
            "--swap-voices", success=False).stderr)
        self.assertEqual(self.count_asr(), 1)

    def test_voice_swap_refuses_ambiguous_diarization_or_single_voice(self):
        for name in ("hymt", "md2audio"):
            (self.bin/name).symlink_to(Path(__file__).with_name("fake_cli.py").resolve())
        args = ["--translate", "zh", "--audio", "--no-notion"]
        for fixture in ("chapters-same-speaker", "split-speakers", "asr-diff-a"):
            marker = self.root/fixture
            marker.touch()
            self.call(URL, *args, "--retranscribe")
            self.assertIn("exactly two spoken anonymous speakers",
                self.call(URL, *args, "--swap-voices", success=False).stderr)
            marker.unlink()
        self.call(URL, *args, "--retranscribe", "--single-voice")
        self.assertIn("no eligible distinct voice pair",
            self.call(URL, *args, "--swap-voices", success=False).stderr)

    def test_ordinary_vad_ingest_checks_every_real_media_input(self):
        # Decode an ordinary audio file containing a pause and inspect the real tool invocations.
        import shutil

        source = self.root / "input.m4a"
        subprocess.run(["ffmpeg", "-v", "error", "-f", "lavfi", "-i",
                        r"aevalsrc=if(between(t\,3\,15)\,0\,0.1*sin(2*PI*440*t)):s=16000:d=23",
                        "-c:a", "alac", source], check=True)
        for name in ("ffmpeg", "ffprobe"):
            tool = self.bin / name
            tool.unlink()
            real = shutil.which(name)
            self.assertIsNotNone(real)
            tool.write_text(f"#!{sys.executable}\nimport json, os, sys\n"
                            f"with open({str(self.root/'media-calls')!r}, 'a') as log:\n"
                            f"    print(json.dumps([{name!r}, *sys.argv[1:]]), file=log)\n"
                            f"os.execv({real!r}, [{real!r}, *sys.argv[1:]])\n")
            tool.chmod(0o700)
        (self.root / "short").touch()
        preview = json.loads(self.call("ingest", URL, "--vad", "--asr-preview").stdout)
        self.assertAlmostEqual(preview["removed_audio_seconds"], 9, delta=0.002)
        self.assertAlmostEqual(preview["estimated_savings_usd"], 9 * 0.20 / 3600, delta=0.000001)
        self.assertEqual(self.count_asr(), 0)
        self.assertFalse((self.episode / "revision.json").exists())
        self.call("ingest", URL, "--vad", "--no-notion")
        seen = set()
        for name, *args in map(json.loads, (self.root/"media-calls").read_text().splitlines()):
            opts = args[:args.index("-i") if "-i" in args else -1]
            self.assertEqual(opts[opts.index("-protocol_whitelist") + 1], "file")
            if "-f" in opts and opts[opts.index("-f") + 1] == "concat":
                seen.add("concat")
                self.assertEqual(opts[opts.index("-safe") + 1], "1")
            else:
                formats = set(opts[opts.index("-format_whitelist") + 1].split(","))
                self.assertTrue({"mov", "flac"} <= formats)
                self.assertFalse({"concat", "hls"} & formats)
                seen.add("probe" if name == "ffprobe" else "vad" if "-af" in args else "slice")
        self.assertEqual(seen, {"probe", "vad", "slice", "concat"})

    def test_doctor_checks_credentials_and_schema_without_submission(self):
        doctor_tool = self.root / "doctor_tool.py"
        doctor_tool.write_text("""#!/usr/bin/env python3
import json
import os
import sys
from pathlib import Path

tool = Path(sys.argv[0]).name
args = sys.argv[1:]
with (Path(os.environ["MOCK_ROOT"]) / "doctor-calls").open("a") as log:
    print(json.dumps([tool, *args]), file=log)
if args in (["--version"], ["-version"]):
    print("fixture version")
elif tool == "elevenlabs" and args == ["auth", "status", "--format", "json"]:
    print(json.dumps({"schemes": [{"logged_in": "MOCK_AUTH" in os.environ}]}))
elif tool == "elevenlabs" and args == ["speech-to-text", "convert", "--help"]:
    print("--diarize")
else:
    raise SystemExit(f"unexpected {tool} invocation: {args}")
""")
        doctor_tool.chmod(0o755)
        for tool in ["elevenlabs", "yt-dlp", "ffmpeg", "ffprobe"]:
            (self.bin / tool).unlink()
            (self.bin / tool).symlink_to(doctor_tool)
        self.assertIn("credentials missing", self.call("doctor", success=False).stdout)
        self.env["MOCK_AUTH"] = "1"
        report = self.call("doctor").stdout
        for tool in ["elevenlabs", "yt-dlp", "ffmpeg", "ffprobe"]:
            self.assertIn(f"{tool} available", report)
        self.assertIn("ElevenLabs credentials present", report)
        self.assertIn("batch diarization CLI true", report)
        self.assertIn("Notion authenticated", report)
        calls = map(json.loads, (self.root / "doctor-calls").read_text().splitlines())
        self.assertEqual([row[1:] for row in calls if row[0] == "elevenlabs"], [
            ["--version"], ["auth", "status", "--format", "json"], ["speech-to-text", "convert", "--help"],
        ] * 2)

    def test_local_tts_voice_volume_and_cache(self):
        (self.root / "short").touch()
        for tool in ["hymt", "md2audio"]:
            (self.bin / tool).symlink_to(Path(__file__).with_name("fake_cli.py").resolve())
        args = [URL, "--no-notion", "--translate", "zh", "--audio", "--single-voice"]
        self.call(*args, "--volume", "1.50", success=False)
        self.assertIn("volume requires", self.call(*args, "--local-tts", "--volume", "1.", success=False).stderr)
        self.assertIn("numeric voice ID", self.call(*args, "--local-tts", "--voice", "named", success=False).stderr)
        for vol in ["1.50", "1.50", "0"]:
            result = self.call(*args, "--local-tts", "--volume", vol)
            self.assertEqual((self.root / result.stdout.strip()).read_bytes(), b"fake mp3")
        calls = [row for row in map(json.loads, (self.root / "calls").read_text().splitlines()) if row[0] == "md2audio"]
        self.assertEqual([row[row.index("--volume") + 1] for row in calls], ["1.50", "0"])
        for row in calls:
            self.assertIn("--local-tts", row)
            self.assertEqual(row[row.index("--voice") + 1], "0")
        self.assertEqual(self.count_asr(), 1)

    def test_retain_audio_false_waits_for_publication_and_preserves_replay(self):
        config = self.root / "config.toml"
        config.write_text("retain_audio = false\n")
        (self.root / "short").touch()
        (self.root / "lose-create").touch()
        args = ["--config", str(config), URL]
        self.call(*args, success=False)
        ep = self.episode
        receipt = ep / "audio.json"
        audio = ep / json.loads(receipt.read_text())["file"]
        self.assertTrue(audio.is_file())
        self.call(*args)
        self.assertFalse(audio.exists())
        self.assertTrue(receipt.is_file())
        self.env["PATH"] = ""
        self.assertIn("first line", self.call(*args, "--no-notion", "--stdout").stdout)
        self.assertEqual(self.count_asr(), 1)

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
        self.assertIn("Schema: compact-v3",header_text)
        self.assertIn("Segments: 130 (S00001–S00130)",header_text)
        self.assertIn("Segments fingerprint: blake3:",header_text)
        asr_fp=next(l.split(": ",1)[1] for l in header_text.splitlines() if l.startswith("ASR fingerprint: "))
        seg_fp=next(l.split(": ",1)[1] for l in header_text.splitlines() if l.startswith("Segments fingerprint: "))
        self.assertNotEqual(asr_fp,seg_fp)
        self.assertEqual(tail_text,f"END OF TRANSCRIPT | Episode: {ep.name} | Revision: r1 | ASR fingerprint: {asr_fp} | Schema: compact-v3 | Segments: 130 (S00001–S00130) | Segments fingerprint: {seg_fp}")
        receipt=json.loads((ep/"notion/verified.json").read_text())
        self.assertEqual(receipt["schema"],"compact-v3")
        self.assertEqual(receipt["segments"],130)
        self.assertEqual(receipt["asr_fingerprint"],asr_fp)
        self.assertEqual(receipt["segments_fingerprint"],seg_fp)
        self.assertEqual(self.count_asr(),1)
        self.assertIn(b"future_field",first)
        self.env["PATH"]=""
        (ep/"download/＜Talk＞_id⧸1.m4a").unlink()
        (ep/"r1/segments.json").unlink()
        for fmt in ["md","srt","vtt"]:
            p=self.call("render",ep.name,"--stdout","--format",fmt,"-o","exports")
            self.assertEqual(p.stdout,(self.root/"exports"/f"{EXPORT_STEM}.{fmt}").read_text())
            if fmt=="md":
                self.assertNotIn("speaker_0",p.stdout)
                self.assertNotIn("speaker_1",p.stdout)
            else:
                self.assertIn("speaker_1: word&lt;&amp;129",p.stdout)
        granular=self.call("render",ep.name,"--granular","--stdout","-o","granular-exports").stdout
        self.assertIn("Schema: granular-v2",granular)
        self.assertIn("**S00001 \\[00:00:00.000\\]**",granular)
        self.assertNotIn("speaker_0",granular)
        self.assertIn("Schema: compact-v3",(ep/"r1/transcript.original.md").read_text())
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

    def test_interrupted_legacy_markdown_migration(self):
        (self.root / "short").touch()
        (self.bin / "hymt").symlink_to(Path(__file__).with_name("fake_cli.py").resolve())
        self.call(URL, "--no-notion")
        rev = self.episode / "r1"
        original = rev / "transcript.original.md"
        modern = original.read_text()
        timed = self.call("render", self.episode.name, "--timestamped", "--stdout", "-o", "timed").stdout
        head = dict(line.strip().split(": ", 1) for line in timed.split("\n\n")[1].splitlines())
        legacy = "\n".join(line for line in timed.splitlines() if not line.startswith("ASR fingerprint:"))
        legacy = legacy.replace(f" | ASR fingerprint: {head['ASR fingerprint']}", "")
        legacy = legacy.replace("compact-v2", "compact-v1").replace("Segments fingerprint:", "Source fingerprint:")
        legacy = legacy.replace(" | S000", " | speaker\\_0 | S000")
        old = ("# \\<Talk\\>\n\nhttps://example.org/p · hymt (zh)\n\n"
               "**S00001 [00:00:00.000] speaker\\_0**\n\nold one\n\n"
               "**S00002–S00003 [00:00:04.000] speaker\\_1**\n\nold rest\n\n")
        for marker in (False, True):
            with self.subTest(matching_marker=marker):
                t = rev / "translations/zh/t1"
                t.mkdir(parents=True, exist_ok=True)
                for f in t.glob("*.json"):
                    f.unlink()
                saved = t / "transcript.md"
                saved.write_text(old)
                original.write_text(modern if marker else legacy)
                if marker:
                    (t / "source.json").write_text(json.dumps({
                        "asr_fingerprint":head["ASR fingerprint"],
                        "segments_fingerprint":head["Segments fingerprint"]}))
                (self.root / "lose-translation").touch()
                args = (URL, "--translate", "zh", "--no-notion")
                self.assertIn("incomplete translation", self.call(*args, success=False).stderr)
                self.assertEqual(saved.read_text(), old)
                calls = (self.root / "hymt-inputs").read_text().splitlines()
                self.call(*args)
                new = (self.root / "hymt-inputs").read_text().splitlines()[len(calls):]
                self.assertEqual(list(map(json.loads, new)), ["second line", "third line"])
                self.assertEqual(original.read_text(), modern)
                self.assertIn("Schema: translated-v2", saved.read_text())
                self.assertEqual(self.count_asr(), 1)
                saved.write_text("arbitrary damage\n")
                self.call(*args, success=False)
                (t / "source.json").unlink()
                self.call(*args, success=False)
                self.assertEqual(saved.read_text(), "arbitrary damage\n")
                self.assertFalse((t / "source.json").exists())

    def test_dubbing_pipeline_resume(self):
        for tool in ("md2audio", "hymt"):
            (self.bin/tool).symlink_to(Path(__file__).with_name("fake_cli.py").resolve())
        for marker in ("pipeline", "interrupt-translation", "interrupt-tts", "short"):
            (self.root/marker).touch()
        args = (URL, "--translate", "zh", "--audio", "--no-notion")
        self.call(*args, success=False)
        self.assertTrue((self.root/"warm-ready").exists())
        spoken = self.root/"spoken"
        self.assertGreaterEqual(len(spoken.read_text().splitlines()), 4)
        tr = self.episode/"r1/translations/zh/t1"
        self.assertFalse((tr/"transcript.md").exists())
        self.call(*args, success=False)
        self.assertTrue((tr/"transcript.md").exists())
        self.assertFalse(list(tr.glob("audio-*/mp3.json")))
        before = (self.root/"hymt-inputs").read_text().splitlines()
        self.assertEqual(len(before), 13)
        self.assertEqual(len(set(before)), 12)
        self.call(*args)
        self.assertEqual((self.root/"hymt-inputs").read_text().splitlines(), before)
        self.assertEqual(self.count_asr(), 1)
        self.assertEqual(len(spoken.read_text().splitlines()), 12)
        self.assertEqual(len(list(tr.glob("audio-*/mp3.json"))), 1)
        synths = [r for r in map(json.loads, (self.root/"calls").read_text().splitlines())
                  if r[0] == "md2audio"]
        self.assertIn("--edge-prewarm", synths[0])
        self.assertNotIn("--edge-prewarm", synths[-1])

    def test_dubbing_pipeline_older_helper_and_opt_out(self):
        for tool in ("md2audio", "hymt"):
            (self.bin/tool).symlink_to(Path(__file__).with_name("fake_cli.py").resolve())
        for marker in ("pipeline", "old-helper", "short"):
            (self.root/marker).touch()
        args = (URL, "--translate", "zh", "--audio", "--no-notion")
        self.call(*args)
        calls = lambda: [row for row in map(json.loads, (self.root/"calls").read_text().splitlines())
                         if row[0] == "md2audio"]
        self.assertEqual(["--edge-prewarm" in row for row in calls()], [True,False])
        self.env["POD2NOTION_EDGE_PIPELINE"] = "0"
        self.env["MD2AUDIO_EDGE_CONCURRENCY"] = "1"
        self.call(*args, "--retranslate")
        self.assertEqual(["--edge-prewarm" in row for row in calls()], [True,False,False])
        self.assertEqual(self.count_asr(), 1)

    def test_translation_and_audio_resume_by_url(self):
        (self.root/"short").touch()
        for tool in ["hymt","md2audio"]:
            (self.bin/tool).symlink_to(Path(__file__).with_name("fake_cli.py").resolve())
        def calls(tool):
            return [row for row in map(json.loads,(self.root/"calls").read_text().splitlines()) if row[0]==tool]

        zh=[URL,"--translate","zh","--no-notion"]
        version = self.root / "hymt-version"
        version.write_text("0.1.0")
        (self.root/"lose-translation").touch()
        self.assertIn("incomplete translation", self.call(*zh, success=False).stderr)
        self.assertEqual(len(calls("hymt")),2)
        version.write_text("0.2.0")
        md=Path(self.call(*zh).stdout.strip())
        self.assertRegex(md.name, r"\.zh\.r1-t1-[a-f0-9]{12}\.hymt\.md$")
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
        self.assertEqual(len(calls("md2audio")),2)
        single_path = self.root / self.call(*limited, "--single-voice").stdout.strip()
        self.assertNotEqual(single_path, mp3)
        self.assertEqual(single_path.read_bytes(), mp3.read_bytes())
        single=calls("md2audio")[-1]
        self.assertNotIn("--multi-speaker",single)
        self.assertNotIn("--speaker-config",single)
        self.assertEqual(single[single.index("--voice")+1],"zh-TW-HsiaoChenNeural")
        self.assertEqual(Path(single[-1]).name,"speech.md")
        self.assertEqual(Path(single[-1]).read_text(),"zh first line\n\nzh second line\n\nzh third line\n\n")
        shared_mp3=self.call(*limited).stdout
        shared=calls("md2audio")[-1]
        shared_config=Path(shared[shared.index("--speaker-config")+1]).read_text()
        self.assertEqual(shared_config.count('voice = "zh-TW-HsiaoChenNeural"'),2)
        self.assertEqual(self.call(*limited,"--random-reuse").stdout,shared_mp3)
        self.call(*limited,"--single-voice","--random-reuse",success=False)
        self.assertEqual(len(calls("hymt")),4)
        self.assertEqual(len(calls("md2audio")),4)
        (self.root/"lose-audio").touch()
        self.call(*zh,"--audio","--resynthesize",success=False)
        self.assertEqual(mp3.read_bytes(),b"fake mp3")
        self.call(*zh,"--audio")
        forced=calls("md2audio")[-2:]
        configs=[Path(row[row.index("--speaker-config")+1]) for row in forced]
        self.assertEqual(configs[0],configs[1])
        self.assertEqual(configs[0].parent.name,"a2")
        self.assertEqual((self.root/"audio-cache").read_text(),str(configs[0].parent/"cache"))
        next_md = self.root / self.call(*zh, "--retranslate").stdout.strip()
        self.assertRegex(next_md.name, r"\.zh\.r1-t2-[a-f0-9]{12}\.hymt-v0\.2\.0\.md$")
        self.assertNotEqual(next_md, self.root / md)
        self.assertTrue((self.root / md).is_file())
        self.assertEqual(len(calls("hymt")),7)
        self.assertTrue(all("--no-cache" in row for row in calls("hymt")[-3:]))
        en=[URL,"--translate","en","--audio","--single-voice","--voice","EN_en-US-JennyNeural.mp3","--no-notion"]
        english = self.root / self.call(*en).stdout.strip()
        self.assertRegex(english.name, r"\.en\.r1-t1-[a-f0-9]{12}\.audio-[a-f0-9]{12}\.hymt-v0\.2\.0\.mp3$")
        audio=calls("md2audio")[-1]
        self.assertNotIn("--multi-speaker",audio)
        self.assertNotIn("--speaker-config",audio)
        self.assertEqual(audio[audio.index("--voice")+1],"en-US-JennyNeural")
        self.assertEqual(Path(audio[-1]).read_text(),"en first line\n\nen second line\n\nen third line\n\n")
        self.assertEqual(self.count_asr(),1)
        self.assertEqual(len(calls("yt-dlp")),2)
        self.env["PATH"]=""
        english.unlink()
        target=self.root/self.call(*en,"-o","again").stdout.strip()
        self.assertEqual(target.name, english.name)
        self.assertEqual(target.read_bytes(),b"fake mp3")
        self.assertEqual((self.root/"hymt-version-probes").read_text().splitlines(),
                         ["0.1.0", "0.2.0", "0.2.0", "0.2.0"])

    def install_recovery_mock(self):
        tool = self.bin / "elevenlabs"
        tool.unlink()
        tool.write_text("""#!/usr/bin/env python3
import json
import os
import sys
from pathlib import Path

root = Path(os.environ["MOCK_ROOT"])
args = sys.argv[1:]
with (root / "calls").open("a") as log:
    print(json.dumps(["elevenlabs", *args]), file=log)
assert args[:2] == ["speech-to-text", "convert"] or args[:3] == ["speech-to-text", "transcripts", "get"]
if "--dry-run" not in args:
    print((root / "provider-reply").read_text(), end="")
""")
        tool.chmod(0o755)
        (self.root / "long").touch()
        self.provider_reply = self.root / "provider-reply"
        self.provider_reply.write_text(json.dumps({"transcription_id": "fixture"}))
        self.completed_reply = json.dumps({"text": "hello", "words": [
            {"text": "hello", "start": 0, "end": 1, "speaker_id": "speaker_0"}
        ]})

    def test_recover_only_preserves_unknown_bytes_and_stops_after_one_part(self):
        self.install_recovery_mock()
        self.call(URL, "--no-notion", success=False)
        ep = self.episode
        rev = ep / "r1"
        part = rev / "part-0000"
        raw, partial = part / "asr.raw.json", part / "response.partial"
        request = (part / "request.json").read_bytes()
        unknown = self.provider_reply.read_bytes()
        self.assertEqual(partial.read_bytes(), unknown)
        self.assertFalse(raw.exists())
        self.assertFalse((part / "blake3.json").exists())
        self.assertEqual(self.count_asr(), 1)
        # An older release may already have renamed the unverified reply to the raw filename.
        partial.rename(raw)
        status = json.loads(self.call("status", ep.name).stdout)
        self.assertEqual((status["parts"], status["saved_parts"], status["pending_parts"]), (2, 0, [0]))
        self.assertIn("unknown ASR outcome", self.call("resume", ep.name, "--no-notion", success=False).stderr)
        self.assertIn("--recover-id", self.call("resume", ep.name, "--recover-only", success=False).stderr)
        (ep / "download/＜Talk＞_id⧸1.m4a").unlink()
        before = (self.root / "calls").read_text()
        args = ["resume", ep.name, "--recover-only", "--recover-id", "fixture"]
        self.call(*args, success=False)
        self.assertEqual(raw.read_bytes(), unknown)
        self.assertEqual(partial.read_bytes(), unknown)
        self.provider_reply.write_text(self.completed_reply)
        self.call(*args)
        self.assertEqual(raw.read_text(), self.completed_reply)
        self.assertTrue((part / "blake3.json").is_file())
        self.assertEqual((part / "request.json").read_bytes(), request)
        for name in ["asr.raw.json", "response.partial"]:
            archives = list(part.glob(f"previous-response-*/{name}"))
            self.assertEqual([f.read_bytes() for f in archives], [unknown])
        self.assertFalse((rev / "part-0001").exists())
        self.assertFalse((rev / "transcript.original.md").exists())
        self.assertFalse((self.root / f"{EXPORT_STEM}.md").exists())
        self.assertIn("no outstanding", self.call(*args, success=False).stderr)
        after = (self.root / "calls").read_text()
        self.assertEqual(list(map(json.loads, after[len(before):].splitlines())), [
            ["elevenlabs", "speech-to-text", "transcripts", "get", "--format", "raw", "--transcription-id", "fixture"]
        ] * 2)
        self.assertEqual(self.count_asr(), 1)

    def test_regular_recover_id_continues_only_with_matching_plan_duration(self):
        self.install_recovery_mock()
        self.call(URL, "--no-notion", success=False)
        ep = self.episode
        plan_file = ep / "r1/plan.json"
        original = plan_file.read_bytes()
        plan = json.loads(original)
        plan["duration"] += 1
        changed = json.dumps(plan)
        plan_file.write_text(changed)
        self.provider_reply.write_text(self.completed_reply)
        args = ["resume", ep.name, "--recover-id", "fixture", "--no-notion"]
        self.assertIn("restore the verified plan", self.call(*args, success=False).stderr)
        self.assertEqual(plan_file.read_text(), changed)
        self.assertEqual(self.count_asr(), 1)
        plan_file.write_bytes(original)
        self.call(*args)
        self.assertEqual(self.count_asr(), 2)
        self.assertTrue((ep / "r1/part-0001/blake3.json").is_file())
        self.assertTrue((ep / "r1/transcript.original.md").is_file())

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
        canonical_md=(ep/"r1/transcript.original.md").read_text()
        self.assertNotIn("part1-speaker_0", canonical_md)
        self.assertNotIn("part2-speaker_0", canonical_md)
        self.assertNotIn("Speaker IDs are local", canonical_md)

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

    def test_quality_is_offline_revision_bound_and_uses_source_word_positions(self):
        (self.root / "quality").touch()
        (self.root / "long").touch()
        self.call(URL, "--no-notion")
        ep = self.episode
        rev = ep / "r1"
        original = (rev / "transcript.original.md").read_bytes()
        segments = (rev / "segments.json").read_bytes()
        saved_raw = {p: p.read_bytes() for p in rev.glob("part-*/asr.raw.json")}
        self.assertEqual(self.count_asr(), 2)
        self.env["PATH"] = ""
        index = self.call("quality", ep.name, "--revision", "1", "--index", "2").stdout
        self.assertEqual(len(index.splitlines()), 2)
        self.assertIn("low_native_logprob=1", index)
        raw_report = (rev / "quality.json").read_bytes()
        report = json.loads(raw_report)
        self.assertEqual(report["revision"], 1)
        for name, value in [("ASR", report["asr_fingerprint"]), ("Segments", report["segments_fingerprint"])]:
            self.assertIn(f"{name} fingerprint: {value}".encode(), original)
        for key, value in {"words": 10, "valid_word_logprobs": 6, "invalid_word_logprobs": 2,
                           "missing_word_logprobs": 2, "spacing": 4, "audio_events": 2,
                           "unknown_kind": 2, "punctuation": 2}.items():
            self.assertEqual(report["coverage"][key], value)
        second_part_negation = next(w for w in report["word_candidates"] if w["part"] == 1 and w["word_index"] == 4)
        self.assertEqual(second_part_negation["reasons"], ["low_native_logprob", "negation_token"])
        self.assertEqual(second_part_negation["source_start"], 54001 / 2 + 0.9)
        numeric = next(w for w in report["word_candidates"] if w["word_index"] == 2)
        self.assertEqual(numeric["reasons"], ["numeric_token"])
        self.assertEqual(numeric["logprob"], -0.0001)
        gaps = report["gap_candidates"]
        self.assertEqual([g["part"] for g in gaps], [0, 1])
        self.assertTrue(all(g["reason"] == "long_gap_candidate" for g in gaps))
        self.call("quality", ep.name)
        self.assertEqual((rev / "quality.json").read_bytes(), raw_report)
        self.assertEqual((rev / "segments.json").read_bytes(), segments)
        self.assertEqual((rev / "transcript.original.md").read_bytes(), original)
        self.assertTrue(all(p.read_bytes() == raw for p, raw in saved_raw.items()))
        self.assertEqual(self.count_asr(), 2)

    def test_second_pass_preview_cloud_budget_resume_and_recovery(self):
        (self.root/"second-pass-fixture").touch()
        (self.root/"quality").touch()
        (self.root/"long").touch()
        self.call(URL, "--no-notion")
        ep = self.episode
        original = {p: p.read_bytes() for p in (ep/"r1").glob("**/*") if p.is_file()}
        args = ["second-pass", ep.name, "--cloud-model", "scribe_v2", "--segment", "S00001",
                "--segment", "S00001", "--segment", "S00003", "--only-segments", "--context-seconds", "0.3"]
        preview = json.loads(self.call(*args).stdout)
        self.assertEqual(self.count_asr(), 2)
        p = preview["preview"]
        self.assertEqual(len(p["windows"]), 2)
        self.assertEqual(p["windows"][0]["start_ms"], 0)
        self.assertEqual(p["windows"][1]["start_ms"], 27000_200)
        self.assertGreater(p["estimated_usd_upper_bound"], 0)
        self.assertFalse((ep/"second-pass-cache").exists())
        self.assertIn("exceed", self.call(*args, "--max-requests", "1", success=False).stderr)
        self.assertIn("preview changed", self.call(*args, "--apply", "fake", "--max-usd", "2", success=False).stderr)
        apply = [*args, "--apply", preview["preview_id"]]
        self.assertIn("requires --max-usd", self.call(*apply, success=False).stderr)
        self.assertIn("exceeds", self.call(*apply, "--max-usd", "0", success=False).stderr)
        self.assertEqual(self.count_asr(), 2)
        approved = [*apply, "--max-usd", "0.001"]
        self.assertIn("request retained", self.call(*approved, success=False).stderr)
        self.assertEqual(self.count_asr(), 4)
        self.assertIn("unknown ASR outcome", self.call(*approved, success=False).stderr)
        self.assertEqual(self.count_asr(), 4)
        key = p["request_keys"][1]
        self.call(*apply, "--recover-id", "bad=transcript-fixture", success=False)
        self.call(*apply, "--recover-id", f"{key}=transcript-fixture")
        report = json.loads(self.call(*approved, "--stdout").stdout)
        self.assertEqual(report["preview_id"], preview["preview_id"])
        first, second = report["windows"]
        self.assertTrue(any(d["op"] == "replace" and d["source"]["text"] == "50"
                            and d["alternate"]["text"] == "70" and d["alternate"]["logprob"] == -0.15
                            for d in first["differences"]))
        self.assertTrue(any(d["op"] == "omission" and d["source"]["text"] == "not"
                            and d["source"]["origin"] == {"part":1, "segment_id":3, "word_index":4}
                            and d["source"]["start"] > 27001 for d in second["differences"]))
        saved = Path(self.call(*approved).stdout.strip())
        self.assertEqual(saved.parent.parent, ep/"r1")
        self.assertEqual(self.count_asr(), 4)
        actions = [json.loads(row)[0] for row in (self.root/"calls").read_text().splitlines()]
        self.assertTrue(set(actions) <= {"ffmpeg", "ffprobe", "elevenlabs", "yt-dlp"})
        self.assertTrue(all(p.read_bytes() == data for p, data in original.items()))
        next((ep/"download").iterdir()).unlink()
        self.assertIn("original audio is missing", self.call(*args, success=False).stderr)

    def test_second_pass_local_vad_original_timing_and_repeat_cache(self):
        import shutil
        source = self.root/"input.m4a"
        subprocess.run(["ffmpeg", "-v", "error", "-f", "lavfi", "-i",
            r"aevalsrc=if(between(t\,3\,15)\,0\,0.1*sin(2*PI*440*t)):s=16000:d=23",
            "-c:a", "alac", source], check=True)
        for name in ("ffprobe", "ffmpeg"):
            (self.bin/name).unlink()
            (self.bin/name).symlink_to(shutil.which(name))
        (self.root/"quality").touch()
        self.call(URL, "--vad", "--no-notion")
        ep = self.episode
        adapter = self.root/"adapter"
        receipt = self.root/"adapter-call"
        real_ffprobe = shutil.which("ffprobe")
        adapter.write_text(f"""#!{sys.executable}
import json, pathlib, subprocess, sys
with pathlib.Path({str(receipt)!r}).open('a') as log:
    print(subprocess.check_output([{real_ffprobe!r}, '-v', 'error', '-show_entries',
        'format=duration', '-of', 'csv=p=0', sys.argv[1]]).decode().strip(), file=log)
print(json.dumps({{"text":"BERT changed", "words":[{{"text":"BERT","start":0,"end":0.6}},
    {{"text":"changed","start":1.0,"end":1.2}}]}}))
""")
        adapter.chmod(0o700)
        args = ["second-pass", ep.name, "--local-cli", str(adapter), "--local-model", "fixture/v1",
                "--segment", "S00002", "--only-segments", "--context-seconds", "0"]
        merged_args = [*args[:-2], "--context-seconds", "9", "--segment", "S00001"]
        merged = json.loads(self.call(*merged_args).stdout)["preview"]["windows"]
        self.assertEqual(len(merged), 1)
        self.assertEqual(merged[0]["segment_ids"], [1, 2])
        self.assertIn("exceed", self.call(*merged_args, "--max-seconds", "20", success=False).stderr)
        preview = json.loads(self.call(*args).stdout)
        self.assertFalse(receipt.exists())
        self.assertEqual(preview["preview"]["estimated_usd_upper_bound"], 0)
        self.assertEqual(preview["preview"]["windows"][0]["start_ms"], 20000)
        apply = [*args, "--apply", preview["preview_id"], "--stdout"]
        report = json.loads(self.call(*apply).stdout)
        difference = next(d for d in report["windows"][0]["differences"] if d["op"] == "replace")
        self.assertEqual(difference["source"]["text"], "delay")
        self.assertAlmostEqual(difference["source"]["start"], 21.1, places=3)
        self.assertAlmostEqual(difference["alternate"]["start"], 21.0)
        self.assertEqual(report, json.loads(self.call(*apply).stdout))
        self.assertEqual(len(receipt.read_text().splitlines()), 1)
        self.assertAlmostEqual(float(receipt.read_text()), 2.0, places=2)
        self.assertEqual(self.count_asr(), 1)

    def test_compact_vs_granular_and_in_place_migration(self):
        (self.root/"monologue").touch()
        def plain(block):
            return "".join(r["plain_text"] for r in block[block["type"]]["rich_text"])

        url = self.call(URL, "--granular").stdout
        ep = self.episode
        granular_blocks = json.loads((self.root/"blocks").read_text())
        self.assertEqual(len(granular_blocks), 124)
        self.assertIn("Schema: granular-v2", plain(granular_blocks[0]))
        self.assertIn("Segments: 121 (S00001–S00121)", plain(granular_blocks[0]))
        self.assertIn("Schema: granular-v2", plain(granular_blocks[-1]))
        self.assertIn("Schema: compact-v3", (ep/"r1/transcript.original.md").read_text())
        self.assertIn("Schema: granular-v2", (self.root/f"{EXPORT_STEM}.md").read_text())
        asr_fp_line = next(l for l in plain(granular_blocks[0]).splitlines() if l.startswith("ASR fingerprint: "))
        seg_fp_line = next(l for l in plain(granular_blocks[0]).splitlines() if l.startswith("Segments fingerprint: "))

        # Republish the same episode in default compact mode: reuses ASR and deletes surplus blocks in place.
        self.assertEqual(self.call(URL).stdout, url)
        self.assertEqual(self.count_asr(), 1)
        self.assertEqual(len(json.loads((self.root/"pages").read_text())), 1)
        compact_blocks = json.loads((self.root/"blocks").read_text())
        readback_blocks = json.loads((ep/"notion/blocks.json").read_text())
        self.assertEqual(compact_blocks, readback_blocks)
        self.assertEqual(len(compact_blocks), 20)
        self.assertLess(len(compact_blocks), len(granular_blocks) // 5)

        header = plain(compact_blocks[0])
        tail = plain(compact_blocks[-1])
        self.assertIn(asr_fp_line, header)
        self.assertIn("Schema: compact-v3", header)
        self.assertIn("Segments: 121 (S00001–S00121)", header)
        self.assertIn(seg_fp_line, header)
        self.assertEqual(plain(compact_blocks[1]), "Full transcript")
        self.assertEqual(
            tail,
            f"END OF TRANSCRIPT | Episode: {ep.name} | Revision: r1 | {asr_fp_line} | Schema: compact-v3 | Segments: 121 (S00001–S00121) | {seg_fp_line}",
        )

        # Verify contiguous ordered speaker-free ranges and exact lossless spoken text across all compact blocks.
        expected_id = 1
        compact_words = []
        for row in compact_blocks[2:-1]:
            locator, body = plain(row).split("\n", 1)
            rng = locator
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

    def test_timestamp_free_migration_reuses_translation_audio_and_notion_page(self):
        import re

        (self.root / "chapters-same-speaker").touch()
        for tool in ["hymt", "md2audio"]:
            (self.bin / tool).symlink_to(Path(__file__).with_name("fake_cli.py").resolve())
        url = self.call(URL, "--timestamped").stdout
        ep = self.episode
        rev = ep / "r1"
        canonical = rev / "transcript.original.md"
        timed = (self.root / f"{EXPORT_STEM}.md").read_text()
        self.assertIn("Schema: compact-v2", timed)
        self.assertIn("Duration: 00:23:20.000", timed)
        self.assertIn("Schema: compact-v3", canonical.read_text())
        self.assertNotIn("Duration:", canonical.read_text())
        args = (URL, "--translate", "zh", "--audio", "--single-voice")
        self.call(*args, "--no-notion")
        translated = rev / "translations/zh/t1/transcript.md"
        modern_translation = translated.read_text()
        old_translation = re.sub(r"## Chapters\n\n.*?\n\n", "", modern_translation, flags=re.S)
        old_translation = old_translation.replace("translated-v2", "translated-v1").replace("ASR: ", "Duration: 00:23:20.000  \nASR: ", 1)
        for timestamp, ids in re.findall(r"\*\*(\d\d:\d\d:\d\d) \| (S[\dS–]+)\*\*", timed):
            old_translation = old_translation.replace(f"**{ids}**", f"**{timestamp} | {ids}**")
        self.assertIn("**00:00:00 | S00001–S00002**", old_translation)
        translated.write_text(old_translation)
        canonical.write_text(timed)
        (self.bin / "hymt").unlink()
        (self.bin / "md2audio").unlink()
        (self.bin / "elevenlabs").unlink()
        # This invocation uses the direct cached-Markdown branch.
        mp3 = self.root / self.call(*args, "--no-notion").stdout.strip()
        self.assertIn("Schema: compact-v3", canonical.read_text())
        self.assertEqual(translated.read_text(), modern_translation)
        self.assertIn("- Opening (S00001–S00002)", modern_translation)
        self.assertEqual(mp3.read_bytes(), b"fake mp3")

        (self.root / "lose-update").touch()
        self.call(*args, success=False)
        self.assertEqual(self.call(*args).stdout, url)
        verified = json.loads((ep / "notion/verified.json").read_text())
        self.assertEqual(verified["schema"], "compact-v3")
        self.assertEqual(self.count_asr(), 1)
        self.assertEqual(len(json.loads((self.root / "pages").read_text())), 1)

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
            "- Intro \\<1\\> (S00001–S00002)\n"
            "- Main Discussion (S00003)\n"
            "- Silent Outro\n\n"
            "## Full transcript\n\n"
        )
        self.assertIn(expected_md, (self.root / f"{EXPORT_STEM}.md").read_text())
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
                "- Intro <1> (S00001–S00002)\n"
                "- Main Discussion (S00003)\n"
                "- Silent Outro",
            ),
        )
        self.assertEqual((blocks[3]["type"], plain(blocks[3])), ("heading_2", "Full transcript"))

        self.env["PATH"] = ""
        for extra in ([], ["--granular"], ["--timestamped"]):
            rendered = self.call("render", ep.name, *extra, "--stdout", "-o", "replay").stdout
            expected = expected_md if not extra else expected_md.replace("- Intro", "- 00:00:00 Intro").replace(
                "- Main Discussion", "- 00:00:05 Main Discussion").replace("- Silent Outro", "- 00:00:20 Silent Outro")
            self.assertIn(expected, rendered)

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

        translated, = self.root.glob(f"{EXPORT_STEM}.zh.*.hymt.md")
        zh_md = translated.read_text()
        for marker in [
            "Schema: translated-v2",
            "Language: zh",
            "Translator: hymt",
            "**S00001**",
            "**S00002**",
            "**S00003**",
            "**S00004**",
            "indistinct background chatter",
            "END OF TRANSCRIPT | Episode:",
        ]:
            self.assertIn(marker, zh_md)
        for leaked in ["speaker_0", "speaker_1", "speaker_2", r"speaker\_2", "Unattributed"]:
            self.assertNotIn(leaked, zh_md)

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

        self.call(
            URL, "--translate", "zh", "--audio", "--voice", "zh-CN-YunyangNeural", "--no-notion",
        )
        shared = calls("md2audio")[-1]
        self.assertEqual(Path(shared[-1]).read_text(), dialogue)
        config = Path(shared[shared.index("--speaker-config") + 1]).read_text()
        self.assertEqual(config.count('voice = "zh-CN-YunyangNeural"'), 2)
        self.assertNotIn("Voice3", config)

    def test_speaker_free_canonical_ignores_stale_speakers_toml_and_migrates_v1_notion(self):
        (self.root / "split-speakers").touch()
        for tool in ["hymt", "md2audio"]:
            (self.bin / tool).symlink_to(Path(__file__).with_name("fake_cli.py").resolve())
        def calls(tool):
            return [row for row in map(json.loads, (self.root / "calls").read_text().splitlines()) if row[0] == tool]
        def plain(block):
            return "".join(r["plain_text"] for r in block[block["type"]]["rich_text"])

        # 1. Baseline ingest + Notion publish creates v2 page with 1 ASR call.
        url = self.call(URL, "--translate", "zh").stdout
        self.assertEqual(url, "https://notion.so/" + "0" * 32 + "\n")
        ep = self.episode
        self.assertEqual(self.count_asr(), 1)
        orig_segments = (ep / "r1/segments.json").read_bytes()

        # 2. Place a stale & corrupt user-owned r1/speakers.toml on disk:
        #    must NEVER be deleted and must NEVER block ingest, render, or translation/TTS.
        corrupt_map = ep / "r1/speakers.toml"
        corrupt_bytes = b'episode = "wrong"\n<<< invalid toml [[[\n'
        corrupt_map.write_bytes(corrupt_bytes)

        # Retired --speakers CLI option is rejected.
        self.call("render", ep.name, "--speakers", str(corrupt_map), success=False)

        # 3. Seed an older compact-v1 Notion page (with Source fingerprint, Speaker mapping, speaker labels,
        #    and extra blocks) and verify in-place migration to compact-v3 with 0 new ASR calls and same URL!
        blocks_db = self.root / "blocks"
        legacy_blocks = [
            {
                "id": "1" * 32,
                "type": "paragraph",
                "paragraph": {
                    "rich_text": [{
                        "type": "text",
                        "text": {"content": "legacy"},
                        "plain_text": (
                            f"Source: https://example.org/p\nEpisode: {ep.name}\nPublisher: unknown\n"
                            "Published: unknown\nDuration: 00:23:20.000\nASR: ElevenLabs / scribe_v3\n"
                            "ASR revision: r1\nSchema: compact-v1\nSegments: 7 (S00001–S00007)\n"
                            f"Source fingerprint: blake3:{'a'*64}\nSpeaker mapping: blake3:{'b'*64}"
                        ),
                    }]
                },
            },
            {
                "id": "2" * 32,
                "type": "heading_2",
                "heading_2": {"rich_text": [{"type": "text", "text": {"content": "Full transcript"}, "plain_text": "Full transcript"}]},
            },
            {
                "id": "3" * 32,
                "type": "paragraph",
                "paragraph": {"rich_text": [{"type": "text", "text": {"content": "old"}, "plain_text": "00:00:00 | John Greer (host; speaker_0) | S00001\nhost intro"}]},
            },
            {
                "id": "4" * 32,
                "type": "paragraph",
                "paragraph": {"rich_text": [{"type": "text", "text": {"content": "extra"}, "plain_text": "00:00:03 | Eliezer Yudkowsky (guest; speaker_1) | S00002\nguest reply"}]},
            },
            {
                "id": "5" * 32,
                "type": "paragraph",
                "paragraph": {"rich_text": [{"type": "text", "text": {"content": "extra"}, "plain_text": "stray old block"}]},
            },
            {
                "id": "6" * 32,
                "type": "paragraph",
                "paragraph": {"rich_text": [{"type": "text", "text": {"content": "extra"}, "plain_text": "another stray block"}]},
            },
            {
                "id": "7" * 32,
                "type": "paragraph",
                "paragraph": {"rich_text": [{"type": "text", "text": {"content": "tail"}, "plain_text": f"END OF TRANSCRIPT | Episode: {ep.name} | Revision: r1 | Schema: compact-v1 | Segments: 7 (S00001–S00007) | Source fingerprint: blake3:{'a'*64}"}]},
            },
        ]
        blocks_db.write_text(json.dumps(legacy_blocks))

        migrated_url = self.call(
            URL, "--translate", "zh", "--audio", "--random-reuse",
            "--voice", "zh-CN-YunxiNeural", "--voice", "zh-TW-HsiaoChenNeural",
        ).stdout
        self.assertEqual(migrated_url, url)
        self.assertEqual(self.count_asr(), 1)
        self.assertEqual(len(json.loads((self.root / "pages").read_text())), 1)
        self.assertEqual(corrupt_map.read_bytes(), corrupt_bytes)
        self.assertEqual((ep / "r1/segments.json").read_bytes(), orig_segments)

        # Migrated Notion page is speaker-free compact-v3 while preserving raw diarization paragraph breaks.
        blocks = json.loads(blocks_db.read_text())
        readback = json.loads((ep / "notion/blocks.json").read_text())
        self.assertEqual(blocks, readback)
        header = plain(blocks[0])
        self.assertIn("Schema: compact-v3", header)
        self.assertIn("ASR fingerprint: blake3:", header)
        self.assertIn("Segments fingerprint: blake3:", header)
        self.assertNotIn("Speaker mapping:", header)
        self.assertEqual(plain(blocks[2]), "S00001\nhost intro")
        self.assertEqual(plain(blocks[3]), "S00002\nguest reply")
        self.assertEqual(plain(blocks[4]), "S00003\nhost followup")
        self.assertEqual(
            plain(blocks[5]),
            "S00004–S00007\nmixed before question part one question part two mixed after",
        )
        all_notion_text = "\n".join(plain(b) for b in blocks)
        for leaked in ["John Greer", "Eliezer", "speaker_0", "speaker_1", "speaker_2", "speaker_6", "Unattributed"]:
            self.assertNotIn(leaked, all_notion_text)

        # Translated Markdown is speaker-free; TTS uses 4 anonymous Voice slots with zero leaked metadata.
        translated, = self.root.glob(f"{EXPORT_STEM}.zh.*.hymt.md")
        zh_md = translated.read_text()
        self.assertIn("Schema: translated-v2", zh_md)
        self.assertIn("**S00001**", zh_md)
        self.assertIn("**S00004–S00007**", zh_md)
        self.assertIn("END OF TRANSCRIPT | Episode:", zh_md)
        for leaked in ["John Greer", "speaker_0", "speaker_1", "speaker_2", "speaker_6", "Unattributed"]:
            self.assertNotIn(leaked, zh_md)

        synth = calls("md2audio")[-1]
        dialogue = Path(synth[-1]).read_text()
        self.assertEqual(
            dialogue,
            "**Voice1:** zh host intro\n\n"
            "**Voice2:** zh guest reply\n\n"
            "**Voice3:** zh host followup\n\n"
            "**Voice4:** zh mixed before question part one question part two mixed after\n\n",
        )
        for leaked in ["John Greer", "speaker_0", "speaker_1", "speaker_2", "speaker_6", "Unattributed"]:
            self.assertNotIn(leaked, dialogue)

        # Single-voice synthesis works cleanly without multi-speaker config and leaks no speaker metadata.
        self.call(
            URL, "--translate", "zh", "--audio", "--single-voice",
            "--voice", "zh-TW-HsiaoChenNeural", "--no-notion",
        )
        single_call = calls("md2audio")[-1]
        self.assertNotIn("--multi-speaker", single_call)
        self.assertNotIn("--speaker-config", single_call)
        self.assertEqual(single_call[single_call.index("--voice") + 1], "zh-TW-HsiaoChenNeural")
        single_speech = Path(single_call[-1]).read_text()
        self.assertEqual(
            single_speech,
            "zh host intro\n\n"
            "zh guest reply\n\n"
            "zh host followup\n\n"
            "zh mixed before question part one question part two mixed after\n\n",
        )
        self.assertNotIn("**Voice", single_speech)

        # Offline replay ignores corrupt speakers.toml, produces speaker-free compact/granular, keeps raw SRT/VTT.
        self.env["PATH"] = ""
        compact_md = self.call("render", ep.name, "--stdout", "-o", "off-cmp").stdout
        granular_md = self.call("render", ep.name, "--granular", "--stdout", "-o", "off-grn").stdout
        self.assertIn("**S00001**", compact_md)
        self.assertIn("**S00001 \\[00:00:00.000\\]**", granular_md)
        for leaked in ["John Greer", "speaker_0", "speaker_2", "speaker_6", "Speaker mapping:"]:
            self.assertNotIn(leaked, compact_md)
            self.assertNotIn(leaked, granular_md)
        for fmt in ("srt", "vtt"):
            sub = self.call("render", ep.name, "--format", fmt, "--stdout", "-o", f"off-{fmt}").stdout
            self.assertIn("speaker_0: host intro", sub)
            self.assertIn("speaker_2: host followup", sub)
        self.assertEqual(corrupt_map.read_bytes(), corrupt_bytes)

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
        compact_a = (self.root / "out-a" / f"{EXPORT_STEM}.md").read_text()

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
        compact_b = (self.root / "out-b" / f"{EXPORT_STEM}.md").read_text()

        self.assertEqual(extract_header_field(compact_b, "ASR revision"), "r1")
        self.assertNotEqual(
            extract_header_field(compact_a, "ASR fingerprint"),
            extract_header_field(compact_b, "ASR fingerprint"),
        )
        self.assertNotEqual(
            extract_header_field(compact_a, "Segments fingerprint"),
            extract_header_field(compact_b, "Segments fingerprint"),
        )

    def test_native_chapters_align_compact_paragraphs_and_preserve_parity(self):
        (self.root / "chapters-same-speaker").touch()
        def plain(block):
            return "".join(r["plain_text"] for r in block[block["type"]]["rich_text"])

        url = self.call(URL).stdout
        self.assertEqual(url, "https://notion.so/" + "0" * 32 + "\n")
        self.assertEqual(self.count_asr(), 1)
        ep = self.episode

        blocks = json.loads((self.root / "blocks").read_text())
        readback = json.loads((ep / "notion/blocks.json").read_text())
        self.assertEqual(blocks, readback)
        self.assertEqual(
            plain(blocks[2]),
            "- Opening (S00001–S00002)\n"
            "- Deep Dive (S00003–S00004)\n"
            "- Closing (S00006)",
        )
        # Transcript blocks start after header, Chapters heading, Chapters body, Full transcript heading.
        transcript_blocks = [plain(b) for b in blocks[4:-1]]
        self.assertEqual(
            transcript_blocks,
            [
                "S00001–S00002\nFirst opening line. Second opening line.",
                "S00003–S00004\nDeep dive starts. Deep dive continues.",
                "S00005\nInterlude in chapter gap.",
                "S00006\nClosing remarks.",
            ],
        )

        # Markdown parity with Notion locators and chapter index.
        md_with_chapters = (self.root / f"{EXPORT_STEM}.md").read_text()
        for expected in [
            "**S00001–S00002**",
            "**S00003–S00004**",
            "**S00005**",
            "**S00006**",
        ]:
            self.assertIn(expected, md_with_chapters)

        benchmark = subprocess.run([
            sys.executable, BENCHMARK / "fidelity.py", BENCHMARK / "synthetic-v1.json",
            "--markdown", self.root / f"{EXPORT_STEM}.md", "--segments", ep / "r1/segments.json",
            "--notion", ep / "notion/blocks.json",
            "--asr-raw", ep / "r1/part-0000/asr.raw.json",
            "--segment-text", ep / "r1/segment-text.json",
        ], capture_output=True, text=True)
        self.assertEqual(benchmark.returncode, 0, benchmark.stderr)
        report = json.loads(benchmark.stdout)
        critical, style = report["cases"]
        self.assertEqual(critical["word"], {
            "insertion": 0, "deletion": 6, "substitution": 3, "reference_units": 23, "error_rate": 9 / 23,
        })
        self.assertEqual({s["kind"]: len(s["errors"]) for s in critical["critical_spans"]}, {
            "conditional": 1, "name": 0, "term": 1, "negation": 1, "quantifier": 1,
            "number": 1, "unit": 0, "proposition": 5, "interruption": 0,
        })
        numeric = next(s for s in critical["critical_spans"] if s["kind"] == "number")
        self.assertEqual(numeric["errors"][0]["candidate_logprob"], -0.0001)
        self.assertEqual(style["word"]["error_rate"], 0)
        self.assertFalse(style["source_character_checks"]["exact_without_whitespace"])
        audited = report["export"]
        self.assertTrue(audited["readback_checked"])
        self.assertEqual(audited["raw_parts_checked"], 1)
        self.assertTrue(audited["native_spacing_checked"])
        self.assertEqual([(r["first"], r["last"]) for r in audited["locators"]], [(1, 2), (3, 4), (5, 5), (6, 6)])
        self.assertEqual([(r["first"], r["last"]) for r in audited["chapters"]], [(1, 2), (3, 4), (6, 6)])
        damaged = self.root / "damaged.md"
        source_segments = ep / "r1/segments.json"
        for replacement in ["Deep dive ends.", "De ep dive starts.", "Deepdive starts."]:
            damaged.write_text(md_with_chapters.replace("Deep dive starts.", replacement))
            negative = subprocess.run([
                sys.executable, BENCHMARK / "fidelity.py", BENCHMARK / "synthetic-v1.json",
                "--markdown", damaged, "--segments", source_segments,
            ], capture_output=True, text=True)
            self.assertNotEqual(negative.returncode, 0)
            self.assertIn("locator speech differs from source", negative.stderr)
        different_speakers = self.root / "different-speakers.json"
        altered = json.loads(source_segments.read_text())
        altered[1]["speaker"] = "fixture-other-speaker"
        different_speakers.write_text(json.dumps(altered))
        negative = subprocess.run([
            sys.executable, BENCHMARK / "fidelity.py", BENCHMARK / "synthetic-v1.json",
            "--markdown", self.root / f"{EXPORT_STEM}.md", "--segments", different_speakers,
        ], capture_output=True, text=True)
        self.assertNotEqual(negative.returncode, 0)
        self.assertIn("locator crosses a source speaker boundary", negative.stderr)

        # Offline replay without chapters merges the same-speaker span into 1 block while keeping
        # segments.json, SRT/VTT, ASR fingerprint, and Segments fingerprint byte-identical.
        self.env["PATH"] = ""
        segs_with = (ep / "r1/segments.json").read_bytes()
        srt_with = self.call("render", ep.name, "--format", "srt", "--stdout", "-o", "sub1").stdout
        vtt_with = self.call("render", ep.name, "--format", "vtt", "--stdout", "-o", "sub1").stdout
        asr_fp_with = next(l for l in md_with_chapters.splitlines() if l.startswith("ASR fingerprint: "))
        seg_fp_with = next(l for l in md_with_chapters.splitlines() if l.startswith("Segments fingerprint: "))

        meta_path = ep / "metadata.json"
        meta = json.loads(meta_path.read_text())
        meta.pop("chapters")
        meta_path.write_text(json.dumps(meta))

        md_without = self.call("render", ep.name, "--stdout", "-o", "no-ch").stdout
        srt_without = self.call("render", ep.name, "--format", "srt", "--stdout", "-o", "sub2").stdout
        vtt_without = self.call("render", ep.name, "--format", "vtt", "--stdout", "-o", "sub2").stdout
        self.assertEqual((ep / "r1/segments.json").read_bytes(), segs_with)
        self.assertEqual(srt_without, srt_with)
        self.assertEqual(vtt_without, vtt_with)
        self.assertIn(asr_fp_with, md_without)
        self.assertIn(seg_fp_with, md_without)
        self.assertIn("**S00001–S00006**", md_without)
        self.assertNotIn("## Chapters", md_without)
        self.assertEqual(self.count_asr(), 1)

    def test_markdown_stage_contract_translation_and_tts_boundaries(self):
        (self.root / "markdown-contract").touch()
        for tool in ["hymt", "md2audio"]:
            (self.bin / tool).symlink_to(Path(__file__).with_name("fake_cli.py").resolve())

        def calls(tool):
            return [row for row in map(json.loads, (self.root / "calls").read_text().splitlines()) if row[0] == tool]

        def hymt_inputs():
            p = self.root / "hymt-inputs"
            return [json.loads(line) for line in p.read_text().splitlines()] if p.exists() else []

        # 1. Translate from validated canonical compact-v3 Markdown (no Notion required).
        zh_path = Path(self.call(URL, "--translate", "zh", "--no-notion").stdout.strip())
        self.assertEqual(self.count_asr(), 1)
        ep = self.episode
        canonical_md = (ep / "r1/transcript.original.md").read_text()
        self.assertIn("Schema: compact-v3", canonical_md)
        self.assertIn("## Chapters", canonical_md)
        self.assertIn("**S00001–S00015**", canonical_md)
        self.assertIn("**S00016**", canonical_md)
        self.assertIn("**S00017**", canonical_md)
        self.assertIn("**S00018**", canonical_md)

        # 2. hymt received the exact 4 canonical paragraph bodies (not legacy 12-segment chunks),
        #    preserving quotations, negations, special chars, and audio-event brackets without
        #    Markdown escapes, and NEVER receiving headers, timestamps, IDs, chapters, or tail.
        inputs = hymt_inputs()
        expected_p1 = " ".join(f"Seg{i + 1}." for i in range(15))
        self.assertEqual(
            inputs,
            [
                expected_p1,
                "[indistinct background chatter]",
                '[laughing] "Don\'t" *never* skip `raw` <1>.',
                "Second speaker reply.",
            ],
        )
        for chunk in inputs:
            for forbidden in [
                "Source:", "Episode:", "ASR fingerprint:", "Segments fingerprint:",
                "Schema:", "Chapters", "Chapter Alpha", "Chapter Beta", "Full transcript",
                "END OF TRANSCRIPT", "00:00:", "S00001", "speaker_0", r"\[", r"\*",
            ]:
                self.assertNotIn(forbidden, chunk)

        # 3. Translated Markdown preserves speaker-free ranges, provenance, and END OF TRANSCRIPT.
        t1_md_path = ep / "r1/translations/zh/t1/transcript.md"
        t1_md = t1_md_path.read_text()
        self.assertEqual(t1_md, (self.root / zh_path).read_text())
        for marker in [
            "Language: zh",
            "Translator: hymt",
            "Schema: translated-v2",
            "Segments: 18 (S00001–S00018)",
            "**S00001–S00015**",
            "**S00016**",
            "**S00017**",
            "**S00018**",
            "END OF TRANSCRIPT | Episode:",
            "| Language: zh | Schema: translated-v2 | Segments: 18 (S00001–S00018) | ASR fingerprint: blake3:",
        ]:
            self.assertIn(marker, t1_md)
        self.assertIn("## Chapters\n\n- Chapter Alpha \\<1\\> (S00001–S00016)", t1_md)
        self.assertNotIn("Duration:", t1_md)
        for forbidden in ["speaker_0", "speaker_1", "speaker_2", "Unattributed"]:
            self.assertNotIn(forbidden, t1_md)

        source_json = json.loads((ep / "r1/translations/zh/t1/source.json").read_text())
        self.assertIn(f"ASR fingerprint: {source_json['asr_fingerprint']}", t1_md)
        self.assertIn(f"Segments fingerprint: {source_json['segments_fingerprint']}", t1_md)

        # 4. --single-voice succeeds even with r1/segments.json deleted before synthesis,
        #    invoking md2audio synth --no-strip --voice <VOICE> with pure speech-only speech.md.
        segs_path = ep / "r1/segments.json"
        segs_path.unlink()
        self.assertFalse(segs_path.exists())
        single_mp3 = self.root / self.call(
            URL, "--translate", "zh", "--audio", "--single-voice",
            "--voice", "zh-TW-HsiaoChenNeural", "--no-notion",
        ).stdout.strip()
        self.assertEqual(single_mp3.read_bytes(), b"fake mp3")
        self.assertFalse(segs_path.exists(), "--single-voice must neither read nor recreate segments.json")
        self.assertEqual(self.count_asr(), 1)
        self.assertEqual(len(calls("hymt")), 4)
        single_call = calls("md2audio")[-1]
        self.assertEqual(single_call[:5], ["md2audio", "synth", "--no-strip", "--voice", "zh-TW-HsiaoChenNeural"])
        self.assertNotIn("--multi-speaker", single_call)
        self.assertNotIn("--speaker-config", single_call)
        self.assertEqual(Path(single_call[-1]).name, "speech.md")
        speech_text = Path(single_call[-1]).read_text()
        self.assertEqual(
            speech_text,
            f"zh {expected_p1}\n\n"
            'zh [laughing] "Don\'t" *never* skip `raw` <1>.\n\n'
            "zh Second speaker reply.\n\n",
        )
        for forbidden in [
            "**Voice", "Source:", "Episode:", "00:00:", "S00001", "END OF TRANSCRIPT",
            "indistinct background chatter", "Chapter Alpha", "speaker_0",
        ]:
            self.assertNotIn(forbidden, speech_text)

        # 5. Multi-voice requires verified r1/segments.json; fails cleanly while deleted, then
        #    succeeds after offline render with 2 anonymous voices (pure event speaker_2 excluded).
        missing_sidecar = self.call(
            URL, "--translate", "zh", "--audio",
            "--voice", "zh-CN-YunyangNeural", "--voice", "zh-TW-HsiaoChenNeural", "--no-notion",
            success=False,
        )
        self.assertIn("segments.json", missing_sidecar.stderr)
        self.assertEqual(len(calls("md2audio")), 1)

        saved_path = self.env["PATH"]
        self.env["PATH"] = ""
        self.call("render", ep.name, "-o", "rebuild")
        self.env["PATH"] = saved_path
        self.assertTrue(segs_path.exists())

        self.call(
            URL, "--translate", "zh", "--audio",
            "--voice", "zh-CN-YunyangNeural", "--voice", "zh-TW-HsiaoChenNeural", "--no-notion",
        )
        self.assertEqual(self.count_asr(), 1)
        self.assertEqual(len(calls("hymt")), 4)
        self.assertEqual(len(calls("md2audio")), 2)
        multi_call = calls("md2audio")[-1]
        self.assertIn("--multi-speaker", multi_call)
        self.assertIn("--speaker-config", multi_call)
        dialogue_text = Path(multi_call[-1]).read_text()
        self.assertEqual(
            dialogue_text,
            f"**Voice1:** zh {expected_p1}\n\n"
            '**Voice1:** zh [laughing] "Don\'t" *never* skip `raw` <1>.\n\n'
            "**Voice2:** zh Second speaker reply.\n\n",
        )
        voices_toml = Path(multi_call[multi_call.index("--speaker-config") + 1]).read_text()
        self.assertNotIn("Voice3", voices_toml)
        for leaked in ["speaker_0", "speaker_1", "speaker_2", "Unattributed"]:
            self.assertNotIn(leaked, dialogue_text)
            self.assertNotIn(leaked, voices_toml)

        # 6. Editing t1/transcript.md directly drives TTS (proving no hidden parallel source),
        #    while corrupting t1/transcript.md fails closed with 0 extra md2audio calls.
        edited_t1 = t1_md.replace("zh Second speaker reply.", "zh Edited translated reply.")
        t1_md_path.write_text(edited_t1)
        self.call(
            URL, "--translate", "zh", "--audio", "--single-voice",
            "--voice", "zh-TW-HsiaoChenNeural", "--no-notion",
        )
        self.assertEqual(len(calls("hymt")), 4)
        self.assertEqual(len(calls("md2audio")), 3)
        self.assertIn("zh Edited translated reply.", Path(calls("md2audio")[-1][-1]).read_text())

        t1_md_path.write_text(
            edited_t1.replace("**S00018**", "**00:00:46 | speaker_1 | S00018**")
        )
        bad_tr = self.call(
            URL, "--translate", "zh", "--audio", "--single-voice",
            "--voice", "zh-TW-HsiaoChenNeural", "--no-notion",
            success=False,
        )
        self.assertIn("speaker label", bad_tr.stderr)
        self.assertEqual(len(calls("md2audio")), 3)
        self.assertEqual(self.count_asr(), 1)

    def test_markdown_formatting_cache_reuse_replay_and_fail_closed_guards(self):
        (self.root / "short").touch()
        for tool in ["hymt", "md2audio"]:
            (self.bin / tool).symlink_to(Path(__file__).with_name("fake_cli.py").resolve())

        def calls(tool):
            return [row for row in map(json.loads, (self.root / "calls").read_text().splitlines()) if row[0] == tool]

        # 1. Baseline ingest + translate + multi-voice + single-voice.
        self.call(URL, "--translate", "zh", "--audio", "--no-notion")
        self.call(
            URL, "--translate", "zh", "--audio", "--single-voice",
            "--voice", "zh-TW-HsiaoChenNeural", "--no-notion",
        )
        ep = self.episode
        self.assertEqual(self.count_asr(), 1)
        self.assertEqual(len(calls("hymt")), 3)
        self.assertEqual(len(calls("md2audio")), 2)

        # 2. Formatting-only layout changes to r1/transcript.original.md reuse 100% of caches.
        canonical_path = ep / "r1/transcript.original.md"
        reformatted = (
            canonical_path.read_text()
            .replace("  \n", "\n")
            .replace("## Full transcript\n\n", "\n## Full transcript\n\n\n")
        )
        canonical_path.write_text(reformatted)
        self.call(URL, "--translate", "zh", "--audio", "--no-notion")
        self.call(
            URL, "--translate", "zh", "--audio", "--single-voice",
            "--voice", "zh-TW-HsiaoChenNeural", "--no-notion",
        )
        self.assertEqual(self.count_asr(), 1)
        self.assertEqual(len(calls("hymt")), 3)
        self.assertEqual(len(calls("md2audio")), 2)

        # 3. Title-only metadata change + offline render updates headers in canonical & translated
        #    Markdown while reusing 100% of hymt chunks and md2audio caches (0 extra calls!).
        meta_path = ep / "metadata.json"
        meta = json.loads(meta_path.read_text())
        meta["title"] = "Renamed Title <v2>"
        meta_path.write_text(json.dumps(meta))
        saved_path = self.env["PATH"]
        self.env["PATH"] = ""
        self.call("render", ep.name, "-o", "rerendered")
        self.env["PATH"] = saved_path
        self.assertTrue(canonical_path.read_text().startswith(r"# Renamed Title \<v2\>"))

        multi_path = self.root / self.call(URL, "--translate", "zh", "--audio", "--no-notion").stdout.strip()
        single_path = self.root / self.call(
            URL, "--translate", "zh", "--audio", "--single-voice",
            "--voice", "zh-TW-HsiaoChenNeural", "--no-notion",
        ).stdout.strip()
        self.assertTrue((ep / "r1/translations/zh/t1/transcript.md").read_text().startswith(r"# Renamed Title \<v2\>"))
        translated = self.root / (multi_path.name.split(".audio-")[0] + ".hymt.md")
        self.assertTrue(translated.read_text().startswith(r"# Renamed Title \<v2\>"))
        self.assertEqual(self.count_asr(), 1)
        self.assertEqual(len(calls("hymt")), 3)
        self.assertEqual(len(calls("md2audio")), 2)

        # 4. Independent offline stage replay works with PATH="".
        self.env["PATH"] = ""
        translated.unlink()
        multi_path.unlink()
        single_path.unlink()
        multi_out = self.root / self.call(
            URL, "--translate", "zh", "--audio", "--no-notion", "-o", "replay-multi"
        ).stdout.strip()
        single_out = self.root / self.call(
            URL, "--translate", "zh", "--audio", "--single-voice",
            "--voice", "zh-TW-HsiaoChenNeural", "--no-notion", "-o", "replay-single"
        ).stdout.strip()
        self.assertEqual(multi_out.read_bytes(), b"fake mp3")
        self.assertEqual(single_out.read_bytes(), b"fake mp3")
        self.assertEqual(multi_out.name, multi_path.name)
        self.assertEqual(single_out.name, single_path.name)
        self.assertTrue((multi_out.parent / translated.name).is_file())
        self.assertTrue((single_out.parent / translated.name).is_file())

        # 5. Fail-closed guards: corrupt canonical Markdown, tampered segments.json, mismatched source.json.
        valid_canonical = canonical_path.read_text()
        canonical_path.write_text(valid_canonical.replace("**S00003**\n\nthird line\n\n", ""))
        self.assertIn(
            "incomplete transcript",
            self.call(URL, "--translate", "zh", "--no-notion", success=False).stderr,
        )
        canonical_path.write_text(valid_canonical)

        segs_path = ep / "r1/segments.json"
        valid_segs = segs_path.read_bytes()
        tampered_segs = json.loads(valid_segs)
        tampered_segs[0]["text"] = "tampered"
        segs_path.write_text(json.dumps(tampered_segs))
        self.assertIn(
            "fingerprint mismatch",
            self.call(URL, "--translate", "zh", "--audio", "--no-notion", success=False).stderr,
        )
        # Single-voice ignores tampered segments.json because it has zero sidecar dependency.
        self.call(
            URL, "--translate", "zh", "--audio", "--single-voice",
            "--voice", "zh-TW-HsiaoChenNeural", "--no-notion", "-o", "replay-single-2",
        )
        segs_path.write_bytes(valid_segs)

        source_path = ep / "r1/translations/zh/t1/source.json"
        bad_source = json.loads(source_path.read_text())
        bad_source["asr_fingerprint"] = "blake3:" + "f" * 64
        source_path.write_text(json.dumps(bad_source))
        self.assertIn(
            "source fingerprint mismatch",
            self.call(URL, "--translate", "zh", "--no-notion", success=False).stderr,
        )
        self.assertEqual(self.count_asr(), 1)
        self.assertEqual(len(calls("hymt")), 3)
        self.assertEqual(len(calls("md2audio")), 2)

    def test_external_process_scope_and_explicit_missing_tool_failures(self):
        (self.root / "short").touch()
        fake_cli = Path(__file__).with_name("fake_cli.py").resolve()
        for tool in ["hymt", "md2audio", "nln"]:
            (self.bin / tool).symlink_to(fake_cli)

        def all_calls():
            p = self.root / "calls"
            return [json.loads(line) for line in p.read_text().splitlines()] if p.exists() else []

        def run_and_audit(*args, success=True, env=None):
            before = len(all_calls())
            proc = subprocess.run(
                [APP, *args],
                cwd=self.root,
                env=self.env if env is None else env,
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc.returncode == 0, success, proc.stderr)
            delta = all_calls()[before:]
            return proc, delta, {row[0] for row in delta}

        # 1. Ordinary --no-notion ingest with hymt, md2audio, nln, and ntn ALL present in PATH:
        #    invokes ONLY yt-dlp, ffprobe, and elevenlabs.
        _, _, tools = run_and_audit(URL, "--no-notion", "-o", "scope-local")
        self.assertEqual(tools, {"yt-dlp", "ffprobe", "elevenlabs"})
        self.assertEqual(self.count_asr(), 1)
        ep = self.episode
        self.assertTrue((self.root / "scope-local" / f"{EXPORT_STEM}.md").is_file())

        # 2. Ordinary Notion publish with hymt and md2audio present in PATH:
        #    invokes ONLY yt-dlp, ffprobe, elevenlabs, and ntn — never hymt or md2audio.
        (self.bin / "nln").unlink()
        pub, _, tools = run_and_audit("https://example.org/other", "-o", "scope-notion")
        self.assertEqual(pub.stdout, "https://notion.so/" + "0" * 32 + "\n")
        self.assertEqual(tools, {"yt-dlp", "ffprobe", "elevenlabs", "ntn"})
        self.assertEqual(self.count_asr(), 2)

        # 3. Offline render (md, --granular, srt, vtt) with PATH="" and no model/API env vars:
        #    invokes 0 external processes and succeeds cleanly.
        offline_env = {"HOME": self.env["HOME"], "PATH": "", "MOCK_ROOT": self.env["MOCK_ROOT"]}
        for args, marker in [
            (("render", ep.name, "--stdout", "-o", "scope-off-md"), "Schema: compact-v3"),
            (("render", ep.name, "--granular", "--stdout", "-o", "scope-off-grn"), "Schema: granular-v2"),
            (("render", ep.name, "--format", "srt", "--stdout", "-o", "scope-off-srt"), "speaker_0: first line"),
            (("render", ep.name, "--format", "vtt", "--stdout", "-o", "scope-off-vtt"), "WEBVTT"),
        ]:
            rendered, delta, tools = run_and_audit(*args, env=offline_env)
            self.assertEqual(delta, [], f"expected 0 external calls for {args}, got {delta}")
            self.assertEqual(tools, set())
            self.assertIn(marker, rendered.stdout)

        # 4. --translate zh --no-notion without hymt in PATH:
        #    fails explicitly mentioning hymt with no silent fallback and 0 extra external calls.
        (self.bin / "hymt").unlink()
        missing_hymt, delta, tools = run_and_audit(
            URL, "--translate", "zh", "--no-notion", "-o", "scope-no-hymt", success=False
        )
        self.assertIn("hymt", missing_hymt.stderr)
        self.assertEqual(delta, [])
        self.assertEqual(tools, set())
        self.assertFalse(list((self.root / "scope-no-hymt").glob(f"{EXPORT_STEM}.zh.*.hymt*.md")))
        self.assertEqual(self.count_asr(), 2)

        # 5. --translate zh --no-notion with hymt and md2audio present:
        #    invokes ONLY hymt (0 md2audio, 0 elevenlabs, 0 ntn).
        (self.bin / "hymt").symlink_to(fake_cli)
        tr_ok, delta, tools = run_and_audit(URL, "--translate", "zh", "--no-notion", "-o", "scope-tr")
        self.assertEqual(tools, {"hymt"})
        self.assertEqual(len(delta), 3)
        self.assertEqual(self.count_asr(), 2)
        zh_md_path = self.root / tr_ok.stdout.strip()
        self.assertTrue(zh_md_path.is_file())
        saved_zh_md = zh_md_path.read_text()
        t1_md_path = ep / "r1/translations/zh/t1/transcript.md"
        self.assertEqual(t1_md_path.read_text(), saved_zh_md)

        # 6. --translate zh --audio --no-notion without md2audio in PATH:
        #    preserves completed translated Markdown and fails explicitly mentioning md2audio
        #    with 0 extra hymt or ASR calls.
        (self.bin / "md2audio").unlink()
        missing_tts, delta, tools = run_and_audit(
            URL, "--translate", "zh", "--audio", "--no-notion", "-o", "scope-no-tts", success=False
        )
        self.assertIn("md2audio", missing_tts.stderr)
        self.assertEqual(delta, [])
        self.assertEqual(tools, set())
        self.assertEqual(t1_md_path.read_text(), saved_zh_md)
        self.assertEqual((self.root / "scope-no-tts" / zh_md_path.name).read_text(), saved_zh_md)
        self.assertFalse(list((self.root / "scope-no-tts").glob(f"{EXPORT_STEM}.zh.*.hymt*.mp3")))
        self.assertEqual(self.count_asr(), 2)

        # 7. --translate zh --audio --no-notion with md2audio restored:
        #    invokes ONLY md2audio + ffprobe (0 extra hymt, 0 extra ASR).
        (self.bin / "md2audio").symlink_to(fake_cli)
        tts_ok, delta, tools = run_and_audit(
            URL, "--translate", "zh", "--audio", "--no-notion", "-o", "scope-tts"
        )
        self.assertEqual(tools, {"md2audio", "ffprobe"})
        self.assertEqual([row[0] for row in delta], ["md2audio", "ffprobe"])
        self.assertEqual(self.count_asr(), 2)
        mp3_path = self.root / tts_ok.stdout.strip()
        self.assertEqual(mp3_path.read_bytes(), b"fake mp3")

    def test_url_canonicalization_cross_variant_offline_asr_cache_reuse(self):
        (self.root / "short").touch()
        data_root = self.root / ".local/share/pod2notion"
        urls_dir = data_root / "urls"
        saved_path = self.env["PATH"]

        def calls(tool):
            p = self.root / "calls"
            return [
                row
                for row in (json.loads(line) for line in p.read_text().splitlines())
                if row[0] == tool
            ] if p.exists() else []

        # 1. YouTube: ingest once via mobile URL with tracking/timestamp/fragment,
        #    then replay every equivalent variant completely offline (PATH="").
        yt_out = Path(
            self.call(
                "https://m.youtube.com/watch?v=5iSl7R6DtaE&si=share1&t=42s#chapter1",
                "--no-notion",
                "-o",
                "yt-out",
            ).stdout.strip()
        )
        yt_md = (self.root / yt_out).read_text()
        self.assertEqual(yt_out.name, "YouTube Episode_5iSl7R6DtaE.md")
        self.assertIn("Source: https://www.youtube.com/watch?v=5iSl7R6DtaE", yt_md)
        self.assertEqual(self.count_asr(), 1)
        yt_dlp_calls = calls("yt-dlp")
        self.assertEqual(len(yt_dlp_calls), 2)
        self.assertEqual(yt_dlp_calls[0][-1], "https://www.youtube.com/watch?v=5iSl7R6DtaE")

        self.env["PATH"] = ""
        for variant in [
            "https://www.youtube.com/watch?v=5iSl7R6DtaE&utm_source=share&fbclid=xyz#frag",
            "https://youtu.be/5iSl7R6DtaE?feature=shared&si=abc&t=1m30s",
            "https://youtube.com/shorts/5iSl7R6DtaE?feature=share",
            "https://www.youtube.com/live/5iSl7R6DtaE?si=live",
            "https://www.youtube-nocookie.com/embed/5iSl7R6DtaE?start=12",
            "https://music.youtube.com/watch?v=5iSl7R6DtaE&si=music",
            "https://www.youtube.com/redirect?event=desc&q=https%3A%2F%2Fyoutu.be%2F5iSl7R6DtaE%3Fsi%3Dwrap",
            "HTTPS://M.YOUTUBE.COM:443/watch?v=5iSl7R6DtaE&pp=ygU",
        ]:
            replayed = self.call(variant, "--no-notion", "--stdout", "-o", "yt-replay").stdout
            self.assertEqual(replayed, yt_md, f"variant mismatch: {variant}")
        self.assertEqual(len(calls("yt-dlp")), 2)
        self.assertEqual(self.count_asr(), 1)

        # 2. X / Twitter: ingest once via twitter.com with tracking params & fragment,
        #    verify yt-dlp receives clean x.com/<user>/status/<id>, then replay all variants offline.
        self.env["PATH"] = saved_path
        tw_out = Path(
            self.call(
                "https://twitter.com/miriberkeley/status/2122788506519134377?s=20&t=abc#reply",
                "--no-notion",
                "-o",
                "tw-out",
            ).stdout.strip()
        )
        tw_md = (self.root / tw_out).read_text()
        self.assertIn("Source: https://x.com/i/status/2122788506519134377", tw_md)
        self.assertEqual(self.count_asr(), 2)
        self.assertEqual(len(calls("yt-dlp")), 4)
        self.assertEqual(
            calls("yt-dlp")[2][-1],
            "https://x.com/miriberkeley/status/2122788506519134377",
        )

        self.env["PATH"] = ""
        for variant in [
            "https://x.com/miriberkeley/status/2122788506519134377",
            "https://mobile.twitter.com/miriberkeley/statuses/2122788506519134377/video/1?s=46&t=xyz",
            "https://www.x.com/miriberkeley/status/2122788506519134377/photo/1",
            "https://mobile.x.com/miriberkeley/status/2122788506519134377/analytics",
            "https://x.com/i/status/2122788506519134377?s=20",
            "https://twitter.com/i/web/status/2122788506519134377",
            "https://fxtwitter.com/miriberkeley/status/2122788506519134377",
            "https://vxtwitter.com/miriberkeley/status/2122788506519134377",
        ]:
            replayed = self.call(variant, "--no-notion", "--stdout", "-o", "tw-replay").stdout
            self.assertEqual(replayed, tw_md, f"variant mismatch: {variant}")
        self.assertEqual(len(calls("yt-dlp")), 4)
        self.assertEqual(self.count_asr(), 2)

        # 3. Generic HTTP(S) URLs: trackers stripped, query order canonicalized, meaningful params kept.
        self.env["PATH"] = saved_path
        gen_out = Path(
            self.call(
                "https://example.org/podcast?b=2&utm_source=rss&a=1&fbclid=fb1&gclid=g1&si=s1#t=10",
                "--no-notion",
                "-o",
                "gen-out",
            ).stdout.strip()
        )
        gen_md = (self.root / gen_out).read_text()
        gen_ep_id = next((self.root / ".local/share/pod2notion/episodes").glob("Generic-*")).name
        self.assertIn("Source: https://example.org/podcast?a=1&b=2", gen_md)
        self.assertEqual(self.count_asr(), 3)
        self.assertEqual(len(calls("yt-dlp")), 6)
        self.assertEqual(calls("yt-dlp")[4][-1], "https://example.org/podcast?b=2&a=1")

        self.env["PATH"] = ""
        replayed_gen = self.call(
            "https://example.org/podcast?a=1&b=2&utm_medium=social&ref_src=tw&ref_url=https%3A%2F%2Fx.com#frag",
            "--no-notion",
            "--stdout",
            "-o",
            "gen-replay",
        ).stdout
        self.assertEqual(replayed_gen, gen_md)
        self.assertEqual(len(calls("yt-dlp")), 6)
        self.assertEqual(self.count_asr(), 3)

        # Distinct resource query params stay distinct episodes.
        self.env["PATH"] = saved_path
        other_gen_out = Path(
            self.call(
                "https://example.org/podcast?a=1&b=3",
                "--no-notion",
                "-o",
                "gen-out-2",
            ).stdout.strip()
        )
        self.assertNotEqual(other_gen_out.stem, gen_out.stem)
        self.assertEqual(self.count_asr(), 4)
        self.assertEqual(len(calls("yt-dlp")), 8)

        # 4. Discovered metadata.webpage_url canonical alias resolves offline too.
        alias_out = Path(
            self.call(
                "https://example.org/short-alias?utm_source=newsletter",
                "--no-notion",
                "-o",
                "alias-out",
            ).stdout.strip()
        )
        alias_md = (self.root / alias_out).read_text()
        self.assertIn("Source: https://example.org/canonical-slug", alias_md)
        self.assertEqual(self.count_asr(), 5)
        self.assertEqual(len(calls("yt-dlp")), 10)

        self.env["PATH"] = ""
        replayed_alias = self.call(
            "https://example.org/canonical-slug?fbclid=abc#section",
            "--no-notion",
            "--stdout",
            "-o",
            "alias-replay",
        ).stdout
        self.assertEqual(replayed_alias, alias_md)
        self.assertEqual(len(calls("yt-dlp")), 10)
        self.assertEqual(self.count_asr(), 5)

        # 5. Clear urls/ completely and verify offline resolution via:
        #    (a) pre-existing episodes/Youtube-... and episodes/Twitter-... known episode keys
        #    (b) legacy raw URL alias with automatic canonical backfill.
        for f in urls_dir.iterdir():
            f.unlink()
        self.assertEqual(list(urls_dir.iterdir()), [])

        self.assertEqual(
            self.call("https://youtu.be/5iSl7R6DtaE?si=brandnew", "--no-notion", "--stdout", "-o", "yt-known").stdout,
            yt_md,
        )
        self.assertEqual(
            self.call(
                "https://twitter.com/i/web/status/2122788506519134377?s=20",
                "--no-notion",
                "--stdout",
                "-o",
                "tw-known",
            ).stdout,
            tw_md,
        )

        # Seed ONLY a legacy raw URL alias for the generic podcast episode.
        legacy_raw = "https://example.org/podcast?b=2&a=1&utm_source=old_legacy"
        legacy_hash = "189252b58c21877e6e4d9721b95ae73847dd027b9edf57b84c39b8319480b20f"
        canonical_hash = "576706f71b8d21371a8aaa726b0bfaaa5bc6021bf28a37289e16809630e98769"
        (urls_dir / legacy_hash).write_text(json.dumps(gen_ep_id))
        self.assertFalse((urls_dir / canonical_hash).exists())

        self.assertEqual(
            self.call(legacy_raw, "--no-notion", "--stdout", "-o", "legacy-1").stdout,
            gen_md,
        )
        self.assertTrue((urls_dir / canonical_hash).is_file())
        self.assertEqual(
            self.call(
                "https://example.org/podcast?a=1&b=2&fbclid=after_backfill#top",
                "--no-notion",
                "--stdout",
                "-o",
                "legacy-2",
            ).stdout,
            gen_md,
        )
        self.assertEqual(len(calls("yt-dlp")), 10)
        self.assertEqual(self.count_asr(), 5)

if __name__ == "__main__":
    unittest.main()
