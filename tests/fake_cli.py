#!/usr/bin/env python3
"""Local CLI doubles. State is isolated in the test's temporary directory."""
import json
import os
import sys
from pathlib import Path

assert "POD2NOTION_TELEGRAM_TOKEN" not in os.environ
args = sys.argv[1:]
tool = Path(sys.argv[0]).name
root = Path(os.environ["MOCK_ROOT"])
page_id = "0" * 32
if tool == "hymt" and args == ["--version"]:
    version = root / "hymt-version"
    if version.is_file():
        with (root / "hymt-version-probes").open("a") as log:
            print(version.read_text().strip(), file=log)
        print("hymt", version.read_text().strip(), "(git 0123456789abcdef)")
        sys.exit(0)
    sys.exit(2)
with (root / "calls").open("a") as f:
    print(json.dumps([tool, *args]), file=f)

def reply(obj):
    print(json.dumps(obj))
    sys.exit(0)

def fail_once(name):
    marker = root / name
    if marker.exists():
        marker.unlink()
        sys.exit(1)

if tool == "hymt":
    source = sys.stdin.read()
    with (root / "hymt-inputs").open("a") as f:
        print(json.dumps(source), file=f)
    if "phrase 6." in source and (root/"interrupt-translation").exists():
        import time
        for _ in range(500):
            if (root/"warm-ready").exists():
                break
            time.sleep(.01)
        fail_once("interrupt-translation")
    if "second line" in source and (root/"lose-translation").exists():
        (root/"lose-translation").unlink()
        notice = "Translation incomplete. Untranslated original paragraphs were retained unchanged. Body line numbers below exclude this notice."
        Path(args[args.index("-o")+1]).write_text(notice+"\n\n"+source)
        sys.exit(0)
    lang = args[args.index("-l") + 1]
    fixture = root / "hymt-translations.json"
    translations = json.loads(fixture.read_text()) if fixture.exists() else {}
    Path(args[args.index("-o") + 1]).write_text(translations.get(source, f"{lang} {source}"))
    sys.exit(0)
if tool == "md2audio":
    edge_policy = "md2audio.lexical.edge.v1"
    report_schema = "md2audio.verification-report.v1"
    if args[0] == "capabilities":
        reply({"schema": "unsupported" if (root / "incompatible-md2audio").exists()
               else "md2audio.capabilities.v1", "provider_config_schema_version": 2,
               "verification": {"modes": ["segment-plan", "edge-preset"], "strict": True,
                                "report_schema": report_schema, "mode_policies": {
                                    "edge-preset": "unsupported" if (root/"edge-wrong-policy").exists()
                                    else edge_policy}}})
    if args[0] == "verify-report" or "--verify" in args:
        import hashlib
        import tomllib

        def sha(data):
            return hashlib.sha256(data).hexdigest()

        validating = args[0] == "verify-report"
        if "--multi-speaker" in args:
            assert args[1:4] == ["--no-strip", "--multi-speaker", "--speaker-config"]
            speakers = tomllib.loads(Path(args[4]).read_text())["speakers"]
            voices = {name: item["voice"] for name, item in speakers.items()}
        else:
            assert args[1:3] == ["--no-strip", "--voice"]
            voices = {"voice": args[3]}
        i = args.index("-o")
        mp3, script, config, report = map(Path, (args[i+1], args[i+2], args[i+4], args[i+6]))
        assert args[i+3] == "--verification-config" and args[i+5] == "--verification-report"
        flags = args[i+7:]
        if validating:
            assert flags == []
        else:
            assert flags in (["--verify", "--free-tier-only"],
                             ["--verify", "--free-tier-only", "--verify-offline"])
        assert config.is_file() and "--provider-config" not in args
        assert "ELEVENLABS_API_KEY" not in os.environ
        text = script.read_bytes()
        assert text and b"Schema:" not in text and b"END OF TRANSCRIPT" not in text
        assert mp3.parent == report.parent == script.parent
        accepted = "verified_asr_consistent"
        identity = dict(schema=report_schema, mode="strict", synthesis_mode="edge-preset",
                        policy=edge_policy, input_file_sha256=sha(text), voice_map=voices,
                        plan_sha256=sha(b"ordered plan"), text_sha256=sha(b"ordered text"),
                        candidate_sha256=sha(b"ordered candidates"),
                        job_sha256=sha(text + json.dumps(voices, sort_keys=True).encode()))
        evidence = [{"id": "turn-000001-split-000001", "private_diff": "PRIVATE_ASR_DIFF"}]
        if validating:
            saved = json.loads(report.read_text())
            if ((root/"reject-edge-validator").exists() or saved["status"] != accepted
                    or saved["segments"] != evidence or any(saved[k] != v for k, v in identity.items())
                    or saved["output"]["sha256"] != sha(mp3.read_bytes())):
                sys.exit(1)
            result = {k: saved[k] for k in ("schema", "status", "plan_sha256", "text_sha256",
                      "candidate_sha256", "output", "input_file_sha256", "synthesis_mode", "voice_map")}
            if (root/"edge-wrong-result").exists():
                result["input_file_sha256"] = sha(b"different input")
            reply(result)
        control = root/"edge-mock-status"
        state = json.loads(control.read_text()) if control.exists() else {"status": accepted}
        status = state["status"]
        code = {accepted: 0, "failed": 1, "bad_args": 2, "unresolved": 3, "deferred": 4}[status]
        if code == 2:
            sys.exit(code)
        output = None
        if status == accepted:
            audio = (root/"tts.mp3").read_bytes() if (root/"tts.mp3").exists() else b"verified mock mp3"
            if mp3.exists():
                assert "--verify-offline" in args and mp3.read_bytes() == audio
            else:
                mp3.write_bytes(audio)
            output = {"frames": 141696, "sample_rate": 24000, "sha256": sha(audio)}
        coverage = {name: int(status == name) for name in
                    (accepted, "failed", "unresolved", "deferred", "pending")}
        public = dict(status=status, output=output, reason="PRIVATE_ASR_DIFF",
                      resume_after_unix=state.get("resume_after_unix"))
        requests = int("--verify-offline" not in args)
        report.write_text(json.dumps({**identity, **public, "segments": evidence, "coverage": coverage,
                                     "budget": {"requests": requests, "audio_seconds": 5.9 * requests}}))
        print(json.dumps({**public, "schema": report_schema, "job_sha256": identity["job_sha256"]}))
        sys.exit(code)
    if args[0] in ("voices", "plan"):
        import tomllib
        provider_path = Path(args[args.index("--provider-config") + 1])
        speaker_path = Path(args[args.index("--speaker-config") + 1])
        provider = tomllib.loads(provider_path.read_text())["providers"]
        speakers = tomllib.loads(speaker_path.read_text())
        assert speakers["schema_version"] == 2
        catalog = {}
        for label, binding in speakers["speakers"].items():
            namespace = binding.get("provider", "edge")
            catalog[label] = {"provider": namespace,
                "profile": "edge" if namespace == "edge" else provider[namespace]["profile"],
                "voice": binding["voice"]}
        if args[0] == "voices":
            reply({"schema": "md2audio.voice-catalog.v1", "speakers": catalog})
        assert "--multi-speaker" in args and "--local-tts" not in args
        reply({"schema": "md2audio.turn-preview.v1", "turns": list(catalog.values())})

    assert args and args[0] == "synth", args
    if "--segment-plan" in args:
        import hashlib
        import wave

        assert len(args) == 7 and args[1] == "--segment-plan" and args[3] == "--provider-config" and args[5] == "-o"
        plan_path = Path(args[2])
        assert Path(args[4]).is_file()
        plan = json.loads(plan_path.read_text())
        assert set(plan) == {"schema", "target_language", "provider", "authorization_ref", "segments"}
        assert plan["schema"] == "md2audio.segment-plan.v1" and plan["provider"] == "local_hq"
        assert plan["authorization_ref"] == "synthetic-flite-fixture" and plan["target_language"] in ("zh", "en")
        for i, entry in enumerate(plan["segments"], 1):
            assert entry["id"] == f"c{i:06d}"
            assert entry["text"].strip()
            ref = entry["reference"]
            clip = (plan_path.parent / ref["audio_path"]).resolve()
            assert clip.is_relative_to(plan_path.parent.resolve())
            assert hashlib.sha256(clip.read_bytes()).hexdigest() == ref["sha256"]
            assert ("text" in ref) == (ref["mode"] == "icl")
            with wave.open(str(clip)) as f:
                assert 3 <= f.getnframes()/f.getframerate() <= 15
                assert f.getsampwidth() == 2
            interval = entry["source"]
            assert interval["start_ms"] <= interval["reference_start_ms"] < interval["reference_end_ms"] <= interval["end_ms"]
        Path(args[6]).write_bytes((root / "tts.mp3").read_bytes())
        fail_once("lose-dubbing")
        sys.exit(0)
    assert "--no-strip" in args, args
    input_path = Path(args[args.index("-o") + 2])
    assert input_path.is_file(), f"missing md2audio input: {input_path}"
    if "--multi-speaker" in args:
        assert "--speaker-config" in args and "--voice" not in args, args
        cfg_path = Path(args[args.index("--speaker-config") + 1])
        assert cfg_path.is_file(), f"missing speaker config: {cfg_path}"
        if "--provider-config" in args:
            import tomllib
            provider_path = args[args.index("--provider-config") + 1]
            assert provider_path == "/dev/stdin"
            config = tomllib.loads(Path(provider_path).read_text())
            assert config["schema_version"] == 2 and config["providers"]
    else:
        assert "--voice" in args and "--speaker-config" not in args, args
        assert args[args.index("--voice") + 1], args
    if (root/"pipeline").exists():
        import tomllib
        assert "ELEVENLABS_API_KEY" not in os.environ
        voices = tomllib.loads(cfg_path.read_text())["speakers"]
        warm = "--edge-prewarm" in args
        if warm and (root/"old-helper").exists():
            sys.exit(2)
        stored = root/"spoken"
        for line in input_path.read_text().splitlines():
            if not line:
                continue
            label, text = line.removeprefix("**").split(":** ", 1)
            key = json.dumps([label, voices[label]["voice"], text])
            if stored.exists() and key in stored.read_text().splitlines():
                continue
            if not warm and "phrase 10." in text:
                fail_once("interrupt-tts")
            with stored.open("a") as log:
                print(key, file=log)
        if warm:
            (root/"warm-ready").touch()
    (root/"audio-cache").write_text(os.environ.get("XDG_CACHE_HOME",""))
    target = Path(args[args.index("-o") + 1])
    target.write_bytes((root/"tts.mp3").read_bytes() if (root/"tts.mp3").exists() else b"fake mp3")
    fail_once("lose-audio")
    sys.exit(0)

if tool == "yt-dlp":
    url = args[-1]
    data = dict(extractor_key="Example", id="id/1", title="<Talk>", webpage_url="https://example.org/p")
    if url.endswith("/other"):
        data.update(id="2", webpage_url=url)
    elif url.startswith("https://www.youtube.com/watch?v="):
        vid = url.split("v=", 1)[1].split("&", 1)[0]
        data.update(
            extractor_key="Youtube",
            id=vid,
            title="YouTube Episode",
            webpage_url=f"https://www.youtube.com/watch?v={vid}",
        )
    elif url.startswith("https://x.com/") and "/status/" in url:
        status_id = url.split("/status/", 1)[1].split("/", 1)[0].split("?", 1)[0]
        data.update(
            extractor_key="Twitter",
            id=status_id,
            title="Twitter Episode",
            webpage_url=url,
        )
    elif url.startswith("https://example.org/podcast?"):
        query_id = url.split("?", 1)[1]
        data.update(
            extractor_key="Generic",
            id=f"pod-{query_id}",
            title="Podcast Episode",
            webpage_url=url,
        )
    elif url == "https://example.org/short-alias" or url.startswith("https://example.org/canonical-slug"):
        data.update(
            extractor_key="Generic",
            id="canonical-slug",
            title="Aliased Episode",
            webpage_url="https://example.org/canonical-slug?ref_src=embed",
        )
    if (root / "metadata-duration").is_file():
        data["duration"] = float((root / "metadata-duration").read_text())
    if (root / "metadata-fixture.json").is_file():
        data.update(json.loads((root / "metadata-fixture.json").read_text()))
    if (root / "chapters").exists():
        data["chapters"] = [
            {"start_time": 0.0, "end_time": 5.0, "title": "Intro <1>"},
            {"start_time": 5.0, "end_time": 12.0, "title": "Main Discussion"},
            {"start_time": 20.0, "end_time": 30.0, "title": "Silent Outro"},
        ]
    if (root / "chapters-same-speaker").exists():
        data["chapters"] = [
            {"start_time": 0.0, "end_time": 5.0, "title": "Opening"},
            {"start_time": 5.0, "end_time": 11.0, "title": "Deep Dive"},
            {"start_time": 14.0, "end_time": 1400.0, "title": "Closing"},
        ]
    if (root / "markdown-contract").exists():
        data["chapters"] = [
            {"start_time": 0.0, "end_time": 40.0, "title": "Chapter Alpha <1>"},
            {"start_time": 40.0, "end_time": 1400.0, "title": "Chapter Beta *2*"},
        ]
    if "--dump-single-json" not in args:
        Path("source.m4a").write_bytes((root/"input.m4a").read_bytes() if (root/"input.m4a").exists() else b"sample")
        data["filepath"] = str(Path("source.m4a").absolute())
    reply(data)
if tool == "ffprobe":
    reply({"streams": [{"index": 0,"sample_rate":"8000","sample_fmt":"s16","channels":1}], "format": {"duration": "54001" if (root/"long").exists() else "1400"}})
if tool == "ffmpeg":
    if any("Number_of_samples" in arg for arg in args):
        source = Path(args[args.index("-i") + 1])
        count = int(source.read_text()) if source.suffix == ".flac" else (54001 if (root/"long").exists() else 1400) * 8000
        print(f"[Parsed_astats_0 @ fixture] Number of samples: {count}", file=sys.stderr)
        sys.exit(0)
    if "-filter:a" in args:
        import re
        start, end = map(int, re.search(r"start_sample=(\d+):end_sample=(\d+)", args[args.index("-filter:a") + 1]).groups())
        Path(args[-1]).write_text(str(end - start))
        sys.exit(0)
    Path(args[-1]).write_bytes(b"mock flac chunk")
    sys.exit(0)
if tool == "elevenlabs":
    if args[:3] == ["speech-to-text", "transcripts", "get"] and (root/"second-pass-fixture").exists():
        assert args[-1] == "transcript-fixture"
        reply(dict(text="", words=[]))
    if "--dry-run" in args:
        sys.exit(0)
    if (root/"long").exists() and "part-0001" in args[args.index("--file")+1]:
        fail_once("lose-second")
    fail_once("lose-asr")
    if (root / "dubbing-asr.json").is_file():
        reply(json.loads((root / "dubbing-asr.json").read_text()))
    if "--use-multi-channel" in args:
        words = [
            dict(text="first track", start=0.1, end=1.7, channel_index=0, type="word"),
            dict(text=" ", type="spacing"),
            dict(text="second track", start=0.5, end=2.2, channel_index=1, type="word"),
        ]
        if (root/"bad-channel").exists():
            words[-1]["channel_index"] = 3
        reply(dict(words=words, text="".join(w["text"] for w in words)))
    if (root/"second-pass-fixture").exists() and args[args.index("--model-id") + 1] == "scribe_v2":
        counter = root/"second-pass-counter"
        attempt = int(counter.read_text()) + 1 if counter.exists() else 1
        counter.write_text(str(attempt))
        if attempt == 2:
            print('{"text":', end='')
            sys.exit(1)
        reply(dict(text="If 70", words=[
            dict(text="If", start=0.1, end=0.2, type="word"),
            dict(text=" ", type="spacing"),
            dict(text="70", start=0.4, end=0.7, type="word", logprob=-0.15),
        ]))
    if (root / "quality").exists():
        words = [
            dict(text="If", type="word", logprob=-0.01, start=0, end=0.3),
            dict(text=" ", type="spacing", logprob=0),
            dict(text="50", type="word", logprob=-0.0001, start=0.4, end=0.8),
            dict(text=" ", type="spacing"),
            dict(text="not", type="word", logprob=-1.2, start=0.9, end=1.2),
            dict(text="!", type="word", start=1.2, end=1.2),
            dict(text="(laughter)", type="audio_event", logprob=-2, start=2, end=3),
            dict(text="BERT", type="word", logprob=0.5, start=11, end=12),
            dict(text="delay", type="word", start=12.1, end=12.5),
            dict(text="legacy", start=12.6, end=13),
        ]
        reply(dict(words=words, text="".join(w["text"] for w in words)))
    if (root / "chapters-same-speaker").exists():
        items = [
            ("First opening line.", 0.0, 1.0),
            ("Second opening line.", 2.6, 3.6),
            ("Deep dive starts.", 5.2, 6.2),
            ("Deep dive continues.", 7.8, 8.8),
            ("Interlude in chapter gap.", 11.2, 12.2),
            ("Closing remarks.", 14.2, 15.2),
        ]
        words = []
        for text, start, end in items:
            words.extend([dict(text=text, start=start, end=end, speaker_id="speaker_0"), dict(text=" ")])
        reply(dict(words=words, text="".join(w["text"] for w in words)))
    if (root / "pipeline").exists():
        words = [dict(text=f"phrase {i}.", start=i, end=i+.8, speaker_id=f"speaker_{i%2}")
                 for i in range(12)]
        reply(dict(text="".join(w["text"] for w in words), words=words))
    if (root / "short").exists():
        lines = ["first line", "second line", "third line"]
        count = 1 if (root / "short-one-speaker").exists() else 2
        words = [dict(text=line, start=i*4,end=i*4+3,speaker_id=f"speaker_{i%count}")
                 for i,line in enumerate(lines)]
        reply(dict(text="".join(lines),words=words))
    if (root / "audio-events").exists():
        items = [
            ("first line", 0, 3, "speaker_0"),
            ("[indistinct background chatter]", 4, 6, "speaker_2"),
            ("second line", 7, 10, "speaker_1"),
            ("[laughing] third line", 11, 14, "speaker_0"),
        ]
        words = [
            dict(text=text, start=start, end=end, speaker_id=speaker)
            for text, start, end, speaker in items
        ]
        reply(dict(text="".join(w["text"] for w in words), words=words))
    if (root / "markdown-contract").exists():
        # 15 consecutive same-speaker segments (<700 chars, <2.5s gaps) merge into ONE compact-v2
        # paragraph S00001–S00015 (proving hymt follows canonical compact paragraphs, not legacy 12-seg chunks).
        items = [
            (f"Seg{i + 1}.", i * 2.0, i * 2.0 + 0.4, "speaker_0")
            for i in range(15)
        ]
        items.extend([
            ("[indistinct background chatter]", 32.0, 34.0, "speaker_2"),
            ('[laughing] "Don\'t" *never* skip `raw` <1>.', 41.0, 44.0, "speaker_0"),
            ("Second speaker reply.", 46.0, 48.0, "speaker_1"),
        ])
        words = []
        for text, start, end, speaker in items:
            words.extend([dict(text=text, start=start, end=end, speaker_id=speaker), dict(text=" ")])
        reply(dict(text="".join(w["text"] for w in words), words=words))
    if (root / "split-speakers").exists():
        items = [
            ("host intro", 0.0, 2.0, "speaker_0"),
            ("guest reply", 3.0, 5.0, "speaker_1"),
            ("host followup", 6.0, 8.0, "speaker_2"),
            ("mixed before", 9.0, 10.0, "speaker_6"),
            ("question part one", 11.6, 12.6, "speaker_6"),
            ("question part two", 14.2, 15.2, "speaker_6"),
            ("mixed after", 16.8, 17.8, "speaker_6"),
        ]
        words = []
        for text, start, end, speaker in items:
            words.extend([dict(text=text, start=start, end=end, speaker_id=speaker), dict(text=" ")])
        reply(dict(text="".join(w["text"] for w in words), words=words))
    if (root / "asr-diff-a").exists() or (root / "asr-diff-b").exists():
        variant_b = (root / "asr-diff-b").exists()
        phrase1 = "perfect" if variant_b else "detect"
        phrase2 = "Lisbon" if variant_b else "nuclear"
        phrase3 = "Treaty" if variant_b else "treaty"
        words = [
            dict(text="Don't", start=0.0, end=0.4, speaker_id="speaker_0"),
            dict(text=" "),
            dict(text=phrase1, start=0.5, end=0.9, speaker_id="speaker_0"),
            dict(text=" "),
            dict(text="it", start=1.0, end=1.2, speaker_id="speaker_0"),
            dict(text=",", start=1.2, end=1.25, speaker_id="speaker_0"),
            dict(text=" "),
            dict(text="wait", start=3.0, end=3.4, speaker_id="speaker_0"),
            dict(text="!", start=3.4, end=3.5, speaker_id="speaker_0"),
            dict(text=" "),
            dict(text="It's", start=3.6, end=3.9, speaker_id="speaker_0"),
            dict(text=" "),
            dict(text=phrase2, start=4.0, end=4.5, speaker_id="speaker_0"),
            dict(text=" "),
            dict(text=phrase3, start=4.6, end=5.0, speaker_id="speaker_0"),
            dict(text=".", start=5.0, end=5.1, speaker_id="speaker_0"),
            dict(text=" "),
            dict(text="你好", start=5.5, end=6.0, speaker_id=None),
            dict(text="，", start=6.0, end=6.1, speaker_id=None),
            dict(text="世界", start=7.7, end=8.2, speaker_id=None),
            dict(text="！", start=8.2, end=8.3, speaker_id=None),
        ]
        reply(dict(words=words, text="".join(w["text"] for w in words)))
    if (root / "monologue").exists():
        words = []
        t = 0.0
        for i in range(121):
            if i == 60:
                speaker = "speaker_1"
                text = "Agreed."
                dur = 1.0
            else:
                speaker = "speaker_0"
                text = f"Sentence {i + 1:03d} explains deterministic lossless transcript paragraph grouping cleanly."
                dur = 4.0
            words.extend([dict(text=text, start=t, end=t + dur, speaker_id=speaker), dict(text=" ")])
            t += dur + (3.0 if i == 90 else 0.2)
        reply(dict(words=words, text="".join(w["text"] for w in words)))
    words = []
    for i in range(130):
        words.extend([dict(text=f"word<&{i}", start=i*10, end=i*10+1, speaker_id=f"speaker_{i%2}"),
                      dict(text=" ")])
    reply(dict(words=words, text="".join(w["text"] for w in words), future_field={"retained": True}))
if tool in {"nln", "ntn"}:
    if args == ["api", "--help"]:
        sys.exit(0)
    path = args[1]
    body = json.load(sys.stdin) if "@-" in args else {}
    if path == "v1/users/me":
        reply({"object": "user"})
    pages_file=root/"pages"
    pages=json.loads(pages_file.read_text()) if pages_file.exists() else {}
    def save_pages():
        pages_file.write_text(json.dumps(pages))
    def runs(payload):
        for run in payload:
            run["plain_text"]=run["text"]["content"]
    if path == "v1/pages":
        page_id=f"{len(pages):032x}"
        page=dict(body,id=page_id,url="https://notion.so/"+page_id)
        runs(page["properties"]["title"]["title"])
        pages[page_id]=page
        save_pages()
        fail_once("lose-create")
        reply(page)
    if path == "v1/search":
        reply({"results": list(pages.values()), "has_more": False})
    resource=path.split("/")[2]
    if path.startswith("v1/pages/"):
        page=pages[resource]
        if "PATCH" in args:
            page["properties"]["title"]["title"]=body["properties"]["title"]["title"]
            runs(page["properties"]["title"]["title"])
            save_pages()
        reply(page)
    if path.endswith("/children"):
        db = root / ("blocks" if resource=="0"*32 else "blocks-"+resource)
        blocks = json.loads(db.read_text()) if db.exists() else []
        if "PATCH" in args:
            import uuid
            for block in body["children"]:
                block["id"]=uuid.uuid4().hex
                runs(block[block["type"]]["rich_text"])
            blocks.extend(body["children"])
            db.write_text(json.dumps(blocks))
            fail_once("lose-append")
            reply({"results": body["children"]})
        offset = next((int(s.split("==")[1], 16) for s in args if s.startswith("start_cursor==")), 0)
        reply({"results": blocks[offset:offset+40], "has_more": offset+40 < len(blocks),
               "next_cursor": f"{offset+40:032x}"})
    if path.startswith("v1/blocks/"):
        for db in root.glob("blocks*"):
            blocks=json.loads(db.read_text())
            for i,row in enumerate(blocks):
                if row["id"]!=resource:
                    continue
                if "DELETE" in args:
                    blocks.pop(i)
                else:
                    row.update(body)
                    runs(row[row["type"]]["rich_text"])
                db.write_text(json.dumps(blocks))
                fail_once("lose-update")
                reply(row)
raise RuntimeError((tool, args))
