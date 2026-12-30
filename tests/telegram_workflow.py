"""Exercise the actual poller, multipart client, checkpoints and codecs against loopback."""
from datetime import datetime, timedelta, timezone
import email
import email.policy
import fcntl
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

APP = Path(sys.argv.pop(1)).resolve()
MODE = sys.argv.pop(1)
URL = "https://youtu.be/5iSl7R6DtaE"
TOKEN = "42:fixture"
ME = 17


OWNER = 71
GROUP = -100017
OTHER = "https://youtu.be/dQw4w9WgXcQ"
THIRD = "https://youtu.be/abcdefghijk"
BOT = "FixtureBot"


def update(n, text=URL, user=ME, chat=ME, kind="private", message_id=None):
    message = {"text": text, "chat": {"type": kind, "id": chat},
               "from": {"id": user, "is_bot": False, "username": f"user{user}"}}
    if message_id is not None:
        message["message_id"] = message_id
    return {"update_id": n, "message": message}


def group(n, text=URL, user=23, chat=GROUP, kind="supergroup", topic=None, reply=None):
    u = update(n, text, user, chat, kind, message_id=1000 + n)
    if topic is not None:
        u["message"].update(is_topic_message=True, message_thread_id=topic)
        u["message"]["chat"]["is_forum"] = True
    if reply is not None:
        u["message"]["reply_to_message"] = reply
    return u


def dm(n, text):
    return update(n, text, OWNER, OWNER, message_id=1000 + n)


class TelegramFixture(unittest.TestCase):
    disable_subtitles = False

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.bin = self.root / "tools"
        self.bin.mkdir()
        fake = Path(__file__).with_name("fake_cli.py").resolve()
        for tool in ["yt-dlp", "elevenlabs", "hymt", "md2audio", "ntn"]:
            (self.bin/tool).symlink_to(fake)
        for tool in ["ffmpeg", "ffprobe"]:
            (self.bin/tool).symlink_to(shutil.which(tool))
        (self.bin/"python3").symlink_to(sys.executable)
        self.updates = []
        self.poll_response = None
        self.upload_names = []
        self.media = []
        self.files = {}
        self.file_bodies = {}
        self.file_gets = []
        self.messages = []
        self.text_messages = {}  # (chat_id, message_id) -> latest successful Telegram Message
        self.audio_messages = {}
        self.last_id = {}
        self.wire = []
        self.member = lambda chat: "creator"
        self.delivery_status = lambda method, fields: 200
        self.close_edit_response = lambda fields, status: False
        self.description = TOKEN
        self.retry_after = lambda method: 0 if method == "getUpdates" else 1
        self.chats = {ME}
        self.top = ""
        self.reject = []
        self.requests = []
        self.errors = []
        self.times = []
        self.interrupt = None
        self.drop_response = None
        self.cap = 40000
        self.extra = ""
        self.chat_allow = ME
        self.data = self.root / "data"
        self.state = self.data / "telegram/bots/42"
        self.config = self.root / "config.toml"
        self.explicit_config = True
        self.env = {k: os.environ[k] for k in ["TMPDIR", "TMP", "TEMP"] if k in os.environ}
        self.env.update(HOME=tmp.name, PATH=str(self.bin), MOCK_ROOT=tmp.name,
                        POD2NOTION_TELEGRAM_TOKEN=TOKEN, NO_PROXY="*", no_proxy="*")
        if MODE == "local":
            self.env.update(NO_PROXY="", no_proxy="", http_proxy="http://127.0.0.1:1")
        (self.root/"short").touch()
        (self.root/"short-one-speaker").touch()
        for ext, rate in [("input.m4a", "128k"), ("tts.mp3", "48k")]:
            subprocess.run(["ffmpeg", "-v", "error", "-f", "lavfi", "-i",
                            "anoisesrc=sample_rate=44100:duration=4:seed=9",
                            "-b:a", rate, self.root/ext], check=True)
        case = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_GET(self):
                prefix = "/file/bot" + TOKEN + "/"
                if not self.path.startswith(prefix):
                    case.errors.append(AssertionError("unexpected file origin or URL prefix"))
                    self.send_error(404)
                    return
                path = self.path[len(prefix):]
                case.file_gets.append(path)
                body = case.file_bodies.get(path)
                if body is None:
                    self.send_error(404)
                    return
                self.send_response(200)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def do_POST(self):
                try:
                    case.assertTrue(self.path.startswith("/bot" + TOKEN + "/"))
                    method = self.path.rsplit("/", 1)[1]
                    case.requests.append(method)
                    body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
                    if "multipart" in self.headers.get("Content-Type", ""):
                        msg = email.message_from_bytes(
                            ("Content-Type: " + self.headers["Content-Type"] + "\r\n\r\n").encode()
                            + body, policy=email.policy.default)
                        case.upload_names.extend(p.get_filename() for p in msg.iter_parts() if p.get_filename())
                        fields = {p.get_param("name", header="content-disposition"):
                                  p.get_payload(decode=True) for p in msg.iter_parts()}
                    else:
                        fields = json.loads(body or b"{}")
                    case.assertNotIn("protect_content", fields)
                    case.wire.append((method, fields))
                    status = 200
                    description = case.description
                    if method == "getMe":
                        result = {"id": 42, "username": BOT}
                    elif method == "getFile":
                        result = dict(case.files[fields["file_id"]])
                    elif method == "getUpdates":
                        case.assertEqual(fields["allowed_updates"], ["message"])
                        if case.poll_response:
                            status, result = case.poll_response(fields["offset"])
                        else:
                            result = [u for u in case.updates if u["update_id"] >= fields["offset"]][:fields["limit"]]
                    elif method == "getChatMember":
                        case.assertEqual(fields["user_id"], OWNER)
                        member = case.member(fields["chat_id"])
                        if isinstance(member, int):
                            status, result = member, None
                        else:
                            result = {"status": member, "user": {"id": OWNER}}
                    else:
                        chat = int(fields["chat_id"])
                        case.assertIn(chat, case.chats)
                        status = case.delivery_status(method, fields)
                        if method == "sendChatAction":
                            case.assertEqual(fields["action"], "upload_document")
                            result = True
                        elif method in ("sendMessage", "editMessageText"):
                            result = None
                            if status == 200:
                                if method == "editMessageText":
                                    case.assertEqual(set(fields), {"chat_id", "message_id", "text"})
                                    ident = fields["message_id"]
                                    existing = case.text_messages.get((chat, ident))
                                    if existing is None:
                                        status = 400
                                        description = "Bad Request: message to edit not found"
                                    elif existing["text"] == fields["text"]:
                                        status = 400
                                        description = "Bad Request: message is not modified"
                                    else:
                                        result = dict(existing, text=fields["text"])
                                else:
                                    ident = case.next_id(chat)
                                    result = {"message_id": ident, "text": fields["text"],
                                              "chat": {"id": chat, "type": "supergroup" if chat < 0 else "private"},
                                              "from": {"id": 42, "is_bot": True, "username": BOT}}
                                    if "message_thread_id" in fields:
                                        result.update(message_thread_id=fields["message_thread_id"], is_topic_message=True)
                            if result is not None:
                                case.text_messages[chat, ident] = result
                                case.messages.append(fields["text"])
                                if fields["text"].startswith(case.drop_response or "\0"):
                                    case.drop_response = None
                                    self.close_connection = True
                                    return
                                if fields["text"].startswith(case.interrupt or "\0"):
                                    case.interrupt = None
                                    os.kill(case.process.pid, signal.SIGKILL)
                            if method == "editMessageText" and case.close_edit_response(fields, status):
                                self.close_connection = True
                                return
                        elif method == "deleteMessage":
                            case.assertEqual(set(fields), {"chat_id", "message_id"})
                            if status == 200 and case.text_messages.pop((chat, fields["message_id"]), None) is None:
                                status = 400
                                description = "Bad Request: message to delete not found"
                            result = status == 200
                        else:
                            key = {"sendAudio":"audio", "sendDocument":"document"}[method]
                            file = fields[key]
                            if isinstance(file, bytes):
                                case.assertLessEqual(len(file), case.cap)
                                case.assertGreater(len(file), 0)
                            else:
                                case.assertTrue(file.startswith("fid"))
                            label = fields.get("caption", "") if case.files else fields["caption"]
                            if isinstance(label, bytes):
                                label = label.decode()
                            if case.files:
                                stage = key
                            else:
                                stage = re.search(r" (OriginalAudio|Transcript|Translation|Speech|English subtitles|中文字幕|中文译文|中文配音|中文 AI 合成配音|AI-translated synthetic dubbing) \(\d+/\d+\)(?: · (?:Swapped voices|已交换音色))?$", label)[1]
                                stage = {"中文译文": "Translation", "中文配音": "Speech", "中文 AI 合成配音": "DubbedSpeech", "AI-translated synthetic dubbing": "DubbedSpeech"}.get(stage, stage)
                                case.assertEqual(key, "audio" if stage in ("OriginalAudio", "Speech", "DubbedSpeech") else "document")
                            case.times.append((stage, time.monotonic()))
                            if case.reject and case.reject[0][0] == stage:
                                _, status = case.reject.pop(0)
                            if status == 200:
                                case.media.append((stage, label, file, case.calls()))
                                if case.interrupt == stage:
                                    case.interrupt = None
                                    os.kill(case.process.pid, signal.SIGKILL)
                            result = {"chat":{"id": chat}, key:{"file_id": f"fid{len(case.media)}"}}
                            if status == 200:
                                result["message_id"] = case.next_id(chat)
                                if "message_thread_id" in fields:
                                    result["message_thread_id"] = int(fields["message_thread_id"])
                                    result["is_topic_message"] = True
                                if key == "audio":
                                    result["from"] = {"id": 42, "is_bot": True, "username": BOT}
                                    result["caption"] = label
                                    case.audio_messages[chat, result["message_id"]] = result
                                if stage == "English subtitles":
                                    result.update(getattr(case, "subtitle_ack", {}))
                    reply = {"ok":True, "result":result}
                    if status != 200:
                        reply = {"ok":False, "error_code":status, "description":description,
                                 "parameters":{"retry_after":case.retry_after(method)}}
                    payload = b"proxy limit" if status == 413 else json.dumps(reply).encode()
                    self.send_response(status)
                    self.send_header("Content-Length", str(len(payload)))
                    self.end_headers()
                    self.wfile.write(payload)
                except Exception as e:
                    case.errors.append(e)
                    self.send_error(500)

        server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        th = threading.Thread(target=server.serve_forever, daemon=True)
        th.start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        self.origin = f"http://127.0.0.1:{server.server_port}"
        # For the cloud-only binary replace only its fixed origin, before executing real curl.
        # The wrapper refuses every other origin; both transports exercise actual HTTP multipart.
        expected = self.origin if MODE == "local" else "https://api.telegram.org"
        curl = self.bin / "curl"
        curl.write_text(f"""#!{sys.executable}
import json, subprocess, sys
from pathlib import Path
data = sys.stdin.read()
file_get = data.startswith('url = "{expected}/file/bot{TOKEN}/')
assert file_get or data.startswith('url = "{expected}/bot{TOKEN}/')
# Only static transport switches may appear in the public process arguments.
args = sys.argv[1:]
fixed = ["--disable"]
if {MODE!r} == "local":
    fixed += ["--noproxy", "*"]
assert args[:len(fixed)] == fixed
opts = args[len(fixed):]
if file_get:
    entries = dict(line.split(" = ", 1) for line in data.splitlines())
    assert set(entries) == {{"url", "output"}}
    destination = Path(json.loads(entries["output"]))
    assert destination.resolve().is_relative_to(Path({str(self.root)!r}).resolve())
    assert opts[opts.index("--config") + 1] == "-"
    assert "--output" not in opts and str(destination) not in opts
    limit = int(opts[opts.index("--max-filesize") + 1])
    assert 0 < limit <= int(Path({str(self.root/"file-limit")!r}).read_text())
    assert opts[opts.index("--write-out") + 1].strip() == "%{{http_code}}"
    assert "--request" not in opts or opts[opts.index("--request") + 1] == "GET"
else:
    assert opts.pop(0) == "--silent" and opts.pop(0) == "--globoff"
    pairs = dict(zip(opts[::2], opts[1::2], strict=True))
    assert len(opts) == 14
    method = data.splitlines()[0].rsplit('/', 1)[1].rstrip(chr(34))
    short = method in ("sendChatAction", "editMessageText", "deleteMessage")
    assert pairs.pop("--max-time") == ("900" if '\\nform = ' in data else "3" if short else "60")
    assert pairs == {{"--proto":"=http,https", "--connect-timeout":"10",
                     "--max-filesize":"4194304", "--write-out":r"\\n%{{http_code}}",
                     "--request":"POST", "--config":"-"}}
assert {TOKEN!r} not in str(args)

raise SystemExit(subprocess.run([{shutil.which('curl')!r}, *sys.argv[1:]],
    input=data.replace({expected!r},{self.origin!r},1).encode()).returncode)
""")
        curl.chmod(0o700)

    def next_id(self, chat):
        self.last_id[chat] = self.last_id.get(chat, 20000) + 1
        return self.last_id[chat]

    def status_messages(self):
        return (msg for msg in self.text_messages.values()
                if not msg["text"].startswith(("Episode title (", "Episode description (",
                                              "Translated episode title (", "Translated episode description (")))

    def metadata_messages(self):
        return [fields for method, fields in self.wire if method == "sendMessage"
                and fields["text"].startswith(("Episode title (", "Episode description ("))]

    def translated_metadata_messages(self):
        return [fields for method, fields in self.wire if method == "sendMessage"
                and fields["text"].startswith(("Translated episode title (", "Translated episode description ("))]

    def calls(self):
        log = self.root/"calls"
        return [json.loads(l) for l in log.read_text().splitlines()] if log.exists() else []

    def paid(self):
        return [r for r in self.calls() if r[:3] == ["elevenlabs","speech-to-text","convert"]
                and "--dry-run" not in r]

    def write_config(self):
        self.config.write_text(self.top + f"[telegram]\nmode='{MODE}'\nallowed_users=[17]\n"
                               f"allowed_chats=[{self.chat_allow}]\nmax_upload_bytes={self.cap}\n"
                               + ("subtitles=false\n" if self.disable_subtitles else "")
                               + (f"endpoint='{self.origin}'\n" if MODE == "local" else "")
                               + self.extra)

    def poll(self, *updates, expected=0, continuous=False):
        self.updates = list(updates)
        self.write_config()
        args = [] if continuous else ["--once"]
        p = self.call("telegram", "run", *args, expected=expected)
        self.assertEqual(self.errors, [])
        self.assertNotIn(TOKEN, p.stdout+p.stderr)
        return p

    def call(self, *args, expected=0):
        flags = ["--config", self.config] if self.explicit_config else []
        self.process = subprocess.Popen([APP, *flags, "--data-dir", self.data, *args],
                                        cwd=self.root, env=self.env, stdout=subprocess.PIPE,
                                        stderr=subprocess.PIPE, text=True)
        try:
            # Some polls drain several jobs and flush their receipts on a slow test disk.
            stdout, stderr = self.process.communicate(timeout=180)
        except subprocess.TimeoutExpired:
            self.process.kill()
            self.process.communicate()
            raise
        p = subprocess.CompletedProcess(args, self.process.returncode, stdout, stderr)
        self.assertEqual(p.returncode, expected, p.stderr)
        return p

    def job(self):
        return json.loads(next((self.state/"jobs").glob("*.json")).read_text())


class Delivery(TelegramFixture):
    # Legacy delivery tests assert the precise attachment sequence with subtitles disabled.
    disable_subtitles = True

    def test_subtitles_resume_in_topic_and_resend_from_receipts(self):
        self.disable_subtitles = False
        self.groups()
        self.cap = 100_000
        topic = 73
        (self.root/"hymt-translations.json").write_text(json.dumps({"YouTube Episode": "回望/未来"}))
        self.reject = [("中文字幕", 403)]
        self.poll(group(1, topic=topic))
        job = self.job()
        self.assertEqual((job["status"], job["stage"]), ("Failed", "ChineseSubtitle upload"))
        self.assertTrue(job["subtitles_pending"])
        stages = ["OriginalAudio", "Transcript", "Translation", "English subtitles"]
        self.assertEqual([r[0] for r in self.media], stages)
        self.assertEqual(self.upload_names[-2:], ["YouTube Episode_5iSl7R6DtaE.en.srt",
                                                "回望⧸未来_5iSl7R6DtaE.zh.srt"])
        self.assertFalse(any(c[0] == "md2audio" for c in self.calls()))
        self.poll(group(2, "/resume " + URL, topic=topic))
        self.assertEqual(self.job()["status"], "Done")
        self.assertNotIn("subtitles_pending", self.job())
        stages.extend(["中文字幕", "Speech"])
        self.assertEqual([r[0] for r in self.media], stages)
        en, zh = self.media[3][2].decode(), self.media[4][2].decode()
        self.assertIn("first line", en)
        self.assertIn("zh ", zh)
        for payload in (en, zh):
            self.assertRegex(payload, r"1\r?\n00:00:00,000 --> 00:00:\d\d,\d{3}")
        docs = [fields for method, fields in self.wire if method == "sendDocument"]
        self.assertEqual([int(f["message_thread_id"]) for f in docs], [topic] * 5)
        self.assertEqual([json.loads(f["reply_parameters"])["message_id"] for f in docs],
                         [1001, 1001, 1001, 1001, 1002])
        before = self.calls()
        self.poll(group(3, "/resend " + URL, topic=topic))
        self.assertEqual([r[0] for r in self.media], stages * 2)
        self.assertEqual([r[2] for r in self.media[-3:-1]], ["fid4", "fid5"])
        self.assertEqual(self.calls(), before)
        self.assertEqual(len(self.paid()), 1)

    def test_unconfirmed_subtitle_is_retried_without_repeating_confirmed_parts(self):
        self.disable_subtitles = False
        self.groups()
        self.cap = 100_000
        self.subtitle_ack = {"message_thread_id": 74}
        self.poll(group(1, topic=73))
        self.assertEqual(self.job()["status"], "Failed")
        self.subtitle_ack = {"message_id": 0}
        self.poll(group(2, "/resume " + URL, topic=73))
        self.assertEqual(self.job()["status"], "Failed")
        self.subtitle_ack = {}
        self.poll(group(3, "/resume " + URL, topic=73))
        self.assertEqual(self.job()["status"], "Done")
        self.assertEqual([item[0] for item in self.media],
                         ["OriginalAudio", "Transcript", "Translation", "English subtitles",
                          "English subtitles", "English subtitles", "中文字幕", "Speech"])
        self.assertEqual(len(self.paid()), 1)

    def test_english_target_translates_missing_chinese_subtitles(self):
        self.disable_subtitles = False
        self.extra = "language='en'\n"
        self.cap = 100_000
        self.poll(update(1))
        self.assertEqual(self.job()["status"], "Done")
        self.assertEqual([m[0] for m in self.media[3:5]], ["English subtitles", "中文字幕"])
        self.assertIn(b"en ", self.media[3][2])
        self.assertIn(b"zh ", self.media[4][2])
        self.assertEqual([n[-7:] for n in self.upload_names if n.endswith(".srt")], [".en.srt", ".zh.srt"])
        self.assertEqual(len(self.paid()), 1)

    def test_uploaded_audio_gets_one_subtitle_pair_for_both_casts(self):
        self.disable_subtitles = False
        (self.root/"short-one-speaker").unlink()
        _, attach = self.original_audio_fixture()
        self.poll(attach(1))
        self.assertEqual(self.job()["status"], "Done")
        self.assertEqual([m[0] for m in self.media],
                         ["audio", "document", "document", "document", "document", "audio", "audio"])
        self.assertEqual([n[-7:] for n in self.upload_names if n.endswith(".srt")],
                         [".en.srt", ".zh.srt"])
        self.assertEqual(len(self.paid()), 1)

    def test_strict_edge_deferral_cached_resume_and_tamper(self):
        config = self.root/"verification.toml"
        config.touch()
        self.extra = f"edge_verification_config='{config}'\n"
        marker = self.root/"edge-mock-status"
        future = int(time.time()) + 900
        marker.write_text(json.dumps(dict(status="deferred", resume_after_unix=future)))
        # Opt-in still goes through the same authorized queue, including the original receipts.
        self.poll(update(1, "/pod --verify-edge " + URL, user=23, chat=23))
        self.assertEqual(self.calls(), [])
        self.poll(update(2, "/pod --verify-edge " + URL))
        initial = self.job()
        self.assertEqual(initial["stage"], "Edge verification")
        self.assertEqual(initial["status"], "Failed")
        self.assertEqual(initial["verification_resume_after"], future)
        sent = initial["sent"]
        self.assertTrue(any(part.get("translation") for part in sent))
        self.assertTrue(all(part["delivered"] for part in sent))
        self.assertFalse(any(".audio-edge-verified-" in part["filename"] for part in sent))
        self.assertTrue(any(f"Unix time {future}" in m["text"] for m in self.status_messages()))
        self.assertFalse(any("PRIVATE_ASR_DIFF" in m["text"] for m in self.status_messages()))
        saved = Path(initial["verification_request"])
        count = len(self.calls())
        self.poll()
        self.poll(update(3, "/resume " + URL))
        self.assertEqual(self.calls()[count:], [])
        self.assertEqual(self.job()["sent"], sent)

        # Prove resuming can deliver after evidence has been completed offline.
        ep, = (self.data/"episodes").iterdir()
        shutil.rmtree(ep/"metadata-translations")
        marker.unlink()
        self.call("resume-edge-verification", saved, "--verify-offline")
        count = len(self.calls())
        self.poll(update(4, "/resume " + URL))
        calls = self.calls()[count:]
        self.assertEqual([row[:2] for row in calls], [
            ["md2audio", "capabilities"], ["md2audio", "verify-report"],
        ])
        self.assertIn("--multi-speaker", calls[1])
        self.assertEqual(self.job()["status"], "Done")
        completed = self.job()["sent"]
        self.assertEqual(completed[:len(sent)], sent)
        self.assertTrue(any(".audio-edge-verified-" in part["filename"] for part in completed[len(sent):]))
        self.assertTrue(any("Completed.\nEdge verification complete. 1/1" in m["text"]
                            for m in self.status_messages()))

        mp3 = saved.with_name("verified.mp3")
        mp3.write_bytes(mp3.read_bytes() + b"tampered")
        uploads = len(self.upload_names)
        count = len(self.calls())
        self.poll(update(5, "/resend " + URL))
        self.assertEqual(self.job()["status"], "Failed")
        self.assertEqual(self.job()["sent"], completed)
        self.assertEqual(len(self.upload_names), uploads)
        self.assertFalse(any(row[:2] == ["md2audio", "synth"] or row[0] in ("hymt", "elevenlabs")
                             for row in self.calls()[count:]))

    def test_strict_edge_due_resume_keeps_original_and_translation_receipts(self):
        config = self.root/"verification.toml"
        config.touch()
        self.extra = f"edge_verification_config='{config}'\nsingle_voice=true\n"
        marker = self.root/"edge-mock-status"
        marker.write_text(json.dumps(dict(status="deferred", resume_after_unix=int(time.time()) - 1)))
        self.poll(update(1, "/pod --verify-edge " + URL))
        initial = self.job()
        # Legacy jobs have the translated metadata on disk but no title in the job.
        initial.pop("translated_title")
        job_path, = (self.state / "jobs").glob("*.json")
        job_path.write_text(json.dumps(initial))
        saved = Path(initial["verification_request"])
        count = len(self.calls())
        marker.unlink()
        # Removing the operator opt-in revokes access at the upload boundary.
        self.extra = "single_voice=true\n"
        self.poll(update(2, "/resume " + URL))
        self.assertEqual(self.calls()[count:], [])
        self.assertEqual(self.job()["sent"], initial["sent"])
        self.extra += f"edge_verification_config='{config}'\n"
        self.poll(update(3, "/resume " + URL))
        delta = self.calls()[count:]
        self.assertEqual([row[:2] for row in delta], [
            ["md2audio", "capabilities"], ["md2audio", "synth"], ["md2audio", "verify-report"],
        ])
        self.assertIn(str(saved.with_name("verification-report.json")), delta[1])
        self.assertIn(str(saved.with_name("verified.mp3")), delta[1])
        self.assertIn("--voice", delta[2])
        self.assertEqual(self.job()["status"], "Done")
        self.assertTrue(self.job()["sent"][-1]["filename"].startswith("zh YouTube Episode_5iSl7R6DtaE.zh."))
        self.assertEqual(self.job()["sent"][:len(initial["sent"])], initial["sent"])

    def test_completed_ordinary_job_can_request_strict_sibling_in_same_topic(self):
        config = self.root/"verification.toml"
        config.touch()
        self.groups(f"edge_verification_config='{config}'\n")
        topic = 71
        self.poll(group(1, "/pod " + URL, topic=topic))
        ordinary, = (self.state/"jobs").glob("*.json")
        original_record = ordinary.read_bytes()
        self.assertEqual(json.loads(original_record)["status"], "Done")
        ep, = (self.data/"episodes").iterdir()
        script = ep/"r1/translations/zh/t1/transcript.md"
        translated = script.read_bytes()
        audio, = (ep/"delivery").glob("*.audio-*.mp3")
        ordinary_bytes = audio.read_bytes()
        count = len(self.calls())
        uploads = len(self.upload_names)

        strict = "/pod --verify-edge " + URL
        self.poll(group(2, strict, topic=topic + 1), group(3, strict, user=24, topic=topic))
        script.write_bytes(translated + b"tampered")
        self.poll(group(4, strict, topic=topic))
        self.assertEqual(list((self.state/"jobs").glob("*.json")), [ordinary])
        self.assertEqual(self.calls()[count:], [])
        script.write_bytes(translated)
        raw, = (ep/"r1").glob("part-*/asr.raw.json")
        hidden = raw.with_suffix(".saved")
        raw.rename(hidden)
        self.poll(group(5, strict, topic=topic))
        self.assertEqual(list((self.state/"jobs").glob("*.json")), [ordinary])
        self.assertEqual(self.calls()[count:], [])
        hidden.rename(raw)

        # The confirmed receipt pins r1/t1 even after another entry point changes its active pointers.
        (ep/"revision.json").write_text("2")
        (ep/"r1/translations/zh/revision.json").write_text("2")
        marker = self.root/"edge-mock-status"
        marker.write_text(json.dumps(dict(status="deferred", resume_after_unix=int(time.time()) - 1)))
        self.poll(group(6, strict, topic=topic))
        sibling, = [p for p in (self.state/"jobs").glob("*.json") if p != ordinary]
        pending = json.loads(sibling.read_text())
        self.assertEqual(pending["status"], "Failed")
        self.assertIn("/r1/translations/zh/t1/", pending["verification_request"])
        self.assertEqual(pending["sent"], [])
        self.assertEqual(len(self.upload_names), uploads)
        self.assertEqual(ordinary.read_bytes(), original_record)
        self.assertEqual([r[:2] for r in self.calls()[count:]], [
            ["md2audio", "capabilities"], ["md2audio", "synth"],
        ])

        marker.unlink()
        count = len(self.calls())
        self.poll(group(7, "/resume " + URL, topic=topic))
        self.assertEqual(self.calls()[count:], [])
        self.assertEqual(json.loads(sibling.read_text())["status"], "Failed")
        shutil.rmtree(ep/"metadata-translations")
        self.poll(group(8, "/resume --verify-edge " + URL, topic=topic))
        self.assertEqual([r[:2] for r in self.calls()[count:]], [
            ["md2audio", "capabilities"], ["md2audio", "synth"], ["md2audio", "verify-report"],
        ])
        verified = json.loads(sibling.read_text())
        self.assertEqual(verified["status"], "Done")
        self.assertTrue(verified["sent"])
        self.assertTrue(all(".audio-edge-verified-" in part["filename"] for part in verified["sent"]))
        self.assertTrue(all(part["filename"].startswith("zh YouTube Episode_5iSl7R6DtaE.zh.")
                            for part in verified["sent"]))
        self.assertEqual(ordinary.read_bytes(), original_record)
        self.assertEqual(audio.read_bytes(), ordinary_bytes)
        self.assertEqual(script.read_bytes(), translated)
        self.assertEqual((ep/"revision.json").read_text(), "2")

        count = len(self.calls())
        self.poll(group(9, "/resend --verify-edge " + URL, topic=topic))
        self.assertEqual([r[:2] for r in self.calls()[count:]], [
            ["md2audio", "capabilities"], ["md2audio", "verify-report"],
        ])
        self.assertEqual(ordinary.read_bytes(), original_record)

    def test_strict_edge_incomplete_subtitle_retry_is_cache_only(self):
        self.disable_subtitles = False
        self.cap = 100_000
        config = self.root/"verification.toml"
        config.touch()
        self.extra = f"language='en'\nedge_verification_config='{config}'\n"
        self.reject = [("中文字幕", 403)]
        self.poll(update(1, "/pod --verify-edge " + URL))
        self.assertEqual(self.job()["stage"], "ChineseSubtitle upload")
        checkpoint, = self.data.glob("episodes/*/r*/translations/en/t*/subtitles/zh/*.json")
        original = checkpoint.read_bytes()
        checkpoint.unlink()
        count = len(self.calls())
        self.poll(update(2, "/resume --verify-edge " + URL))
        self.assertEqual(self.job()["status"], "Failed")
        self.assertEqual(self.job()["stage"], "subtitle preparation")
        self.assertFalse(checkpoint.exists())
        checkpoint.write_bytes(original)
        self.poll(update(3, "/resume --verify-edge " + URL))
        self.assertEqual(self.job()["status"], "Done")
        self.assertEqual([m[0] for m in self.media].count("English subtitles"), 1)
        self.assertEqual([m[0] for m in self.media].count("中文字幕"), 1)
        self.assertFalse(any(row[0] == "hymt" for row in self.calls()[count:]))
        self.assertEqual(len(self.paid()), 1)

    def test_strict_edge_retry_before_checkpoint_is_cache_only(self):
        self.disable_subtitles = False
        config = self.root/"verification.toml"
        self.extra = f"edge_verification_config='{config}'\n"
        self.poll(update(1, "/pod --verify-edge " + URL))
        initial = self.job()
        self.assertEqual(initial["stage"], "TTS")
        self.assertNotIn("verification_request", initial)
        self.assertEqual(sum(n.endswith(".srt") for n in self.upload_names), 2)
        ep, = (self.data/"episodes").iterdir()
        shutil.rmtree(ep/"metadata-translations")
        (ep/json.loads((ep/"audio.json").read_text())["file"]).unlink()
        config.touch()
        count = len(self.calls())
        self.poll(update(2, "/resume --verify-edge " + URL))
        self.assertEqual(self.job()["status"], "Done")
        self.assertEqual([r[:2] for r in self.calls()[count:]], [
            ["md2audio", "capabilities"], ["md2audio", "synth"], ["md2audio", "verify-report"],
        ])
        self.assertEqual(self.job()["sent"][:len(initial["sent"])], initial["sent"])
        self.assertEqual(sum(n.endswith(".srt") for n in self.upload_names), 2)

    def prepare_dubbing_fixture(self):
        self.cap = 2_000_000
        source = self.root / "rehearsal.m4a"
        subprocess.run(["ffmpeg", "-v", "error", "-f", "lavfi", "-i",
            r"aevalsrc=if(between(t\,4\,8)\,0\,0.1*sin(2*PI*440*t)):s=24000:d=12",
            "-c:a", "aac", source], check=True)
        source.replace(self.root / "input.m4a")
        words = [{"text": "This is synthetic speech.", "start": 0.2, "end": 3.8,
                  "type": "word", "speaker_id": "speaker_0"},
                 {"text": " ", "type": "spacing"},
                 {"text": "So is this speech.", "start": 8.2, "end": 11.8,
                  "type": "word", "speaker_id": "speaker_1"}]
        (self.root / "dubbing-asr.json").write_text(json.dumps({
            "text": "".join(word["text"] for word in words), "language_code": "eng", "words": words}))

    def dubbing_scope(self, chat, topic=None):
        import hashlib

        ep, = (self.data / "episodes").iterdir()
        opts = ("dub", ep.name, "--target", "zh", "--authorization-ref", "synthetic-flite-fixture")
        manifest = Path(self.call(*opts).stdout.strip())
        review = hashlib.sha256(manifest.read_bytes()).hexdigest()
        config = self.root / "providers.toml"
        config.touch()
        scoped = (*opts, "--approve-review", review, "--provider-config", config,
                  "--telegram-chat", str(chat))
        return scoped if topic is None else (*scoped, "--telegram-topic", str(topic))

    def test_approved_dubbing_delivery_keeps_preset_and_reference_assets_separate(self):
        self.prepare_dubbing_fixture()
        self.poll(update(1, message_id=1001))
        original = self.job()
        self.assertEqual(original["status"], "Done")
        preset = ["OriginalAudio", "Transcript", "Translation", "Speech", "Speech"]
        self.assertEqual([row[0] for row in self.media], preset)
        completion = self.text_messages[ME, original["progress_id"]]
        ep, = (self.data / "episodes").iterdir()
        scoped = self.dubbing_scope(ME)
        (self.root / "lose-dubbing").touch()
        self.call(*scoped, expected=1)
        self.assertFalse((ep / "dubbing-delivery").exists())
        result = self.call(*scoped)
        approval = re.search(r"Telegram dubbing approval ([0-9a-f]{64})", result.stderr)[1]
        self.assertTrue(Path(result.stdout.strip()).is_file())

        def request(n, command, reply, key=approval):
            item = update(n, f"/{command} {key}", message_id=1000 + n)
            item["message"]["reply_to_message"] = reply
            return item

        other = self.call(*scoped[:-1], str(OWNER))
        wrong_chat = re.search(r"Telegram dubbing approval ([0-9a-f]{64})", other.stderr)[1]
        before = self.calls()
        self.poll(request(2, "dub", {**completion, "forward_origin": {"type": "user"}}))
        self.assertEqual(len(self.media), len(preset))
        self.poll(request(3, "dub", completion, wrong_chat))
        self.assertEqual(len(self.media), len(preset))
        self.assertIn("No matching dubbing approval", self.messages[-1])
        self.poll(request(4, "dub", completion))
        self.assertEqual([row[0] for row in self.media], preset + ["DubbedSpeech"])
        self.assertIn("zh ", self.media[-1][1])
        self.assertIn("中文 AI 合成配音", self.media[-1][1])
        self.assertRegex(self.upload_names[-1],
                         r"^zh YouTube Episode_5iSl7R6DtaE\.zh\.synthetic-dub-[a-f0-9]{12}\.hymt\.mp3$")
        dub_title = [f for m, f in self.wire if m == "sendAudio"][-1]["title"].decode()
        self.assertRegex(dub_title, r"^zh .+\.zh\.synthetic-dub-[a-f0-9]{12}\.hymt\.mp3$")
        self.assertEqual(self.calls(), before)
        self.assertEqual(len(list((self.state / "jobs").glob("*.json"))), 2)
        self.poll(request(5, "dub", completion))
        self.assertEqual(len(self.media), len(preset) + 1)
        self.poll(request(6, "resend_dub", completion))
        self.assertEqual(self.media[-1][0], "DubbedSpeech")
        self.assertEqual(len(self.media), len(preset) + 2)
        self.assertIsInstance(self.media[-1][2], str)
        self.assertEqual([f for m, f in self.wire if m == "sendAudio"][-1]["title"], dub_title)
        self.assertEqual(self.calls(), before)
        self.assertEqual(len(self.paid()), 1)
        self.assertFalse(any("references/" in str(payload) for _, payload in self.wire))

    def test_approved_dubbing_can_be_the_only_audio_edition(self):
        self.prepare_dubbing_fixture()
        self.groups('voices=["zh-CN-YunyangNeural"]\n')
        topic = 84
        self.poll(group(1, "/pod --no-preset " + URL, topic=topic))
        original = self.job()
        self.assertEqual(original["status"], "Done")
        self.assertTrue(original["no_preset"])
        self.assertFalse(original["edition"]["audio"])
        self.assertEqual([row[0] for row in self.media], ["OriginalAudio", "Transcript", "Translation"])
        self.assertFalse(any(row[0] == "md2audio" for row in self.calls()))

        before = self.calls()
        self.groups('language="en"\n')
        self.poll(group(2, "/resend " + URL, topic=topic))
        original = self.job()
        self.assertEqual(original["status"], "Done")
        self.assertTrue(original["no_preset"])
        self.assertFalse(original["edition"]["audio"])
        self.assertEqual(original["edition"]["translate"], "zh")
        self.assertEqual(self.calls(), before)
        self.assertEqual([row[0] for row in self.media],
                         ["OriginalAudio", "Transcript", "Translation"] * 2)

        completion = self.text_messages[GROUP, original["progress_id"]]
        result = self.call(*self.dubbing_scope(GROUP, topic))
        approval = re.search(r"Telegram dubbing approval ([0-9a-f]{64})", result.stderr)[1]
        before = self.calls()
        self.poll(group(3, f"/dub {approval}", topic=topic, reply=completion))
        self.assertEqual(self.media[-1][0], "DubbedSpeech")
        self.assertEqual(len(self.media), 7)
        self.assertEqual(self.calls(), before)
        self.assertEqual(len(self.paid()), 1)

    def test_uploaded_episode_can_skip_preset_and_deliver_approved_dubbing(self):
        self.prepare_dubbing_fixture()
        self.groups('voices=["zh-CN-YunyangNeural"]\nmax_audio_input_bytes=2000000\n')
        (self.root / "file-limit").write_text("2000000")
        source = (self.root / "input.m4a").read_bytes()
        remote = "audio/uploaded.m4a"
        attrs = {"file_id": "uploaded", "file_unique_id": "original", "file_size": len(source)}
        self.files["uploaded"] = {**attrs, "file_path": remote}
        self.file_bodies[remote] = source
        topic = 86

        def upload(n, caption):
            item = group(n, topic=topic)
            msg = item["message"]
            del msg["text"]
            msg["audio"] = {**attrs, "file_name": "Archive.m4a"}
            msg["caption"] = caption
            return item

        submitted = self.poll(upload(1, "/pod --no-preset"))
        self.assertEqual(self.job()["status"], "Done", submitted.stderr)
        replayed = self.poll(upload(2, "/resend"))
        original = self.job()
        self.assertEqual(original["status"], "Done", replayed.stderr)
        self.assertTrue(original["no_preset"])
        self.assertFalse(original["edition"]["audio"])
        self.assertEqual([row[0] for row in self.media], ["audio", "document", "document"] * 2)
        self.assertFalse(any(row[0] in ("yt-dlp", "md2audio") for row in self.calls()))
        result = self.call(*self.dubbing_scope(GROUP, topic))
        approval = re.search(r"Telegram dubbing approval ([0-9a-f]{64})", result.stderr)[1]
        completion = self.text_messages[GROUP, original["progress_id"]]
        before = self.calls()
        self.poll(group(3, f"/dub {approval}", topic=topic, reply=completion))
        self.assertEqual(len(self.media), 7)
        self.assertEqual(self.media[-1][0], "audio")
        self.assertIn("中文 AI 合成配音", self.media[-1][1])
        self.assertEqual(self.calls(), before)
        self.assertEqual(len(self.paid()), 1)

    def test_approved_dub_can_follow_a_verified_terminal_preset_failure(self):
        self.prepare_dubbing_fixture()
        self.groups('voices=["zh-CN-YunyangNeural"]\nrandom_reuse=false\n')
        topic = 85
        self.reject = [("Translation", 403)]
        self.poll(group(1, topic=topic))
        early = self.job()
        self.assertEqual((early["status"], early["stage"]), ("Failed", "Translation upload"))
        early_anchor = self.text_messages[GROUP, early["progress_id"]]
        result = self.call(*self.dubbing_scope(GROUP, topic))
        approval = re.search(r"Telegram dubbing approval ([0-9a-f]{64})", result.stderr)[1]
        before = self.calls()
        self.poll(group(2, f"/dub {approval}", topic=topic, reply=early_anchor))
        self.assertEqual(self.calls(), before)
        self.assertEqual(len(self.jobs()), 1)
        self.assertEqual([row[0] for row in self.media], ["OriginalAudio", "Transcript"])

        self.poll(group(3, "/resume " + URL, topic=topic))
        failed = self.job()
        self.assertEqual((failed["status"], failed["stage"]), ("Failed", "TTS"))
        anchor = self.text_messages[GROUP, failed["progress_id"]]
        self.assertIn("reply here with /dub APPROVAL", anchor["text"])
        before = self.calls()
        self.poll(group(4, f"/dub {approval}", topic=topic, reply={**anchor, "text": "Completed."}),
                  group(5, f"/dub {approval}", topic=topic, user=24, reply=anchor),
                  group(6, f"/dub {approval}", topic=topic + 1, reply=anchor),
                  group(7, f"/dub {approval}", topic=topic, reply={**anchor, "forward_origin": {}}))
        self.assertEqual(len(self.jobs()), 1)
        self.assertEqual(len(self.media), 3)
        self.assertEqual(self.calls(), before)
        self.poll(group(8, f"/dub {approval}", topic=topic, reply=anchor))
        self.assertEqual([row[0] for row in self.media], ["OriginalAudio", "Transcript", "Translation", "DubbedSpeech"])
        self.assertEqual(self.calls(), before)

        self.reject = [("Speech", 403)]
        self.poll(group(9, "/resume --single-voice " + URL, topic=topic))
        original, = [job for job in self.jobs() if "dub" not in job]
        self.assertEqual((original["status"], original["stage"]), ("Failed", "Speech upload"))
        anchor = self.text_messages[GROUP, original["progress_id"]]
        before = self.calls()
        self.poll(group(10, f"/resend_dub {approval}", topic=topic, reply=anchor))
        self.assertEqual(self.media[-1][0], "DubbedSpeech")
        self.assertEqual(len(self.media), 5)
        self.assertEqual(self.calls(), before)
        self.assertEqual(len(self.paid()), 1)

    def test_translated_captions_use_cached_target_metadata_on_legacy_resend(self):
        title = "Original bilingual title 🎧 " + "🎵" * 650
        description = "Source description " + "文字" * 2100
        (self.root / "metadata-fixture.json").write_text(json.dumps({"title":title, "description":description}))
        (self.root / "hymt-version").write_text("0.1.0")
        self.poll(update(1))
        self.assertEqual(len(self.paid()), 1)
        for kind, caption, _, _ in self.media:
            if kind in ("Translation", "Speech"):
                self.assertTrue(caption.startswith("zh Original bilingual title"))
                self.assertIn("中文译文" if kind == "Translation" else "中文配音", caption)
            else:
                self.assertTrue(caption.startswith("Original bilingual title"))
            self.assertLessEqual(len(caption.encode("utf-16-le")) // 2, 1024)
        metadata = self.translated_metadata_messages()
        self.assertEqual(len(metadata), 3)
        self.assertTrue(any("zh Source description" in row["text"] for row in metadata))
        old_path, = (self.state / "jobs").glob("*.json")
        old = json.loads(old_path.read_text())
        original = next(sent.copy() for sent in old["sent"] if sent["filename"].endswith(".m4a"))
        old.pop("edition", None)
        old.pop("casting", None)
        for sent in old["sent"]:
            if sent.get("translation") and sent["filename"].endswith(".mp3"):
                # An earlier release uploaded source-titled audio with the same edition suffix.
                sent["filename"] = sent["filename"].removeprefix("zh ")
            elif sent.pop("translation", None):
                sent["filename"] = old["filename"] + ".zh." + sent["filename"].rsplit(".", 1)[-1]
        old_path.write_text(json.dumps(old))
        uploads = len(self.upload_names)
        before = len(self.media)
        counts = self.calls()
        self.extra = "language='en'\n"
        (self.root / "hymt-version").write_text("9.9.9")
        self.poll(update(2, "/resend " + URL))
        self.assertEqual(len(self.media), 2 * before)
        self.assertEqual([type(row[2]) for row in self.media[before:]], [str, str, bytes, bytes])
        self.assertTrue(all("zh Original bilingual title" in row[1] for row in self.media[-2:]))
        md, audio = self.upload_names[uploads:]
        for name in (md, audio):
            self.assertTrue(name.startswith("zh Original bilingual title 🎧 "), name)
            self.assertLessEqual(len(name.encode()), 240)
        self.assertRegex(md, r"\.zh\.r1-t1-[a-f0-9]{12}\.hymt-v0\.1\.0\.md$")
        self.assertRegex(audio, r"\.zh\.r1-t1-[a-f0-9]{12}\.audio-[a-f0-9]{12}\.hymt-v0\.1\.0\.mp3$")
        sends = [f for m, f in self.wire if m == "sendAudio"]
        self.assertNotIn("title", sends[-2])
        self.assertEqual(sends[-2]["audio"], original["file_id"])
        current_original = next(sent for sent in self.job()["sent"] if sent["variant"] == original["variant"])
        self.assertEqual(current_original["filename"], original["filename"])
        self.assertNotIn("translation", current_original)
        track_title = sends[-1]["title"].decode()
        self.assertEqual(track_title, ("zh " + title)[:128] + ".zh." + audio.rsplit(".zh.", 1)[1])
        audio_id = next(s["file_id"] for s in self.job()["sent"] if s["filename"] == audio)
        self.poll(update(3, "/resend " + URL))
        latest = [f for m, f in self.wire if m == "sendAudio"][-1]
        self.assertEqual(latest["audio"], audio_id)
        self.assertEqual(latest["title"], track_title)
        self.assertEqual(self.upload_names[uploads:], [md, audio])
        self.assertEqual(len(self.paid()), 1)
        self.assertFalse(any(row[0] in ("hymt", "md2audio") for row in self.calls()[len(counts):]))
        self.assertEqual(len(self.translated_metadata_messages()), 9)

        before = len(self.media)
        title = "中文原节目 🎧"
        (self.root / "metadata-fixture.json").write_text(json.dumps({"title": title}))
        self.poll(update(4, OTHER))
        fresh = self.media[before:]
        self.assertEqual([kind for kind, *_ in fresh], ["OriginalAudio", "Transcript", "Translation", "Speech"])
        for kind, caption, *_ in fresh:
            expected = f"en {title}" if kind in ("Translation", "Speech") else title
            self.assertTrue(caption.startswith(f"{expected} · {kind} ("))
        delivered = [row["text"] for row in self.translated_metadata_messages()[9:]]
        self.assertTrue(any(f"en {title}" in text for text in delivered))
        self.assertTrue(any("No description was provided by the source." in text for text in delivered))

    def test_unauthorized_and_oversized_audio_attachments_never_download(self):
        self.extra = "max_audio_input_bytes=500000\n"
        entries = []
        for n, user, size in [(1, 98, 40), (2, ME, 500_001)]:
            item = update(n, user=user, chat=user, message_id=1000+n)
            del item["message"]["text"]
            item["message"]["voice"] = {"file_id":"upload_id", "file_unique_id":"unique", "file_size":size}
            entries.append(item)
        self.poll(*entries)
        self.assertNotIn("getFile", self.requests)
        message, = [s for s in self.messages if "download limit" in s]
        self.assertIn("500000-byte", message)
        self.assertIn("Send a smaller file", message)
        self.assertNotIn("upload_id", message)
        self.assertEqual(self.calls(), [])

    def test_uploaded_audio_voice_file_preview_and_job_vad_pin(self):
        self.cap = 2_000_000
        self.top = "vad = true\n"
        self.extra = "confirm_over_secs=1\nmax_audio_input_bytes=2000000\n"
        (self.root / "file-limit").write_text("2000000")
        source = self.root / "archive.wav"
        if MODE == "local":
            self.extra += f'local_audio_file_root="{self.root}"\n'
        subprocess.run(["ffmpeg", "-v", "error", "-f", "lavfi", "-i",
            r"aevalsrc=if(between(t\,2\,12)\,0\,0.1*sin(2*PI*440*t)):s=16000:d=14",
            "-c:a", "pcm_s16le", source], check=True)
        raw = source.read_bytes()
        (self.root / "dubbing-asr.json").write_text(json.dumps({
            "text": "Hello.", "words": [{"text":"Hello.", "start":0.2, "end":1.7, "speaker_id":"speaker_0"}]
        }))

        def attach(n, kind, caption, unique="owner-same-audio"):
            fid = f"upload_{n}"
            remote = f"audio/source_{n}.wav"
            attrs = {"file_id": fid, "file_unique_id": unique, "file_size": len(raw)}
            local_path = str(source) if MODE == "local" and kind == "audio" else remote
            self.files[fid] = {**attrs, "file_path": local_path}
            self.file_bodies[remote] = raw
            item = update(n, message_id=1000+n)
            msg = item["message"]
            del msg["text"]
            msg[kind] = attrs if kind == "voice" else {**attrs, "file_name": "My upload.WAV"}
            msg["caption"] = caption
            return item

        self.poll(attach(1, "audio", "/pod --no-vad --asr-preview"))
        quote, = [text for text in self.messages if text.startswith("ASR preview.")]
        self.assertIn("14.00 billable seconds", quote)
        self.assertIn("Removed 0.000 audio seconds, estimated savings $0.000000.", quote)
        self.assertIn("No ASR submitted.", quote)
        self.assertEqual(self.calls(), [])
        self.assertEqual(len(self.file_gets), 0 if MODE == "local" else 1)
        self.poll(attach(2, "audio", "/pod --vad --asr-preview", unique="trim-preview"))
        quote = [text for text in self.messages if text.startswith("ASR preview.")][-1]
        self.assertIn("7.00 billable seconds", quote)
        self.assertIn("Removed 7.000 audio seconds, estimated savings $0.000389.", quote)
        self.assertIn("No ASR submitted.", quote)
        self.assertEqual(self.calls(), [])
        self.assertFalse(list((self.data / "episodes").glob("*/revision.json")))

        self.poll(attach(3, "voice", "/pod"))
        def records():
            return [json.loads(p.read_text()) for p in (self.state/"jobs").glob("*.json")]
        active, = [j for j in records() if not j["asr_preview"]]
        self.assertEqual(active["status"], "AwaitingConfirm")
        self.assertTrue(active["vad_default"])
        self.assertTrue(any("/confirm " + active["ticket"] in text for text in self.messages))
        self.assertEqual(len(self.paid()), 0)

        self.top = "vad = false\n"
        self.poll(update(4, "/confirm " + active["ticket"], message_id=1004))
        active, = [j for j in records() if not j["asr_preview"]]
        self.assertEqual(active["status"], "Done")
        self.assertEqual(len(self.paid()), 1)
        ep, = (self.data / "episodes").iterdir()
        plan = json.loads((ep / "r1" / "plan.json").read_text())
        self.assertTrue(plan["settings"]["vad"])
        self.assertEqual(plan["parts"][0]["samples"]["ranges"], [[0, 56000], [168001, 224000]])
        audio = json.loads((ep / "audio.json").read_text())
        self.assertEqual((ep / audio["file"]).read_bytes(), raw)
        self.assertFalse(any(row[0] == "yt-dlp" for row in self.calls()))
        self.assertTrue(any(re.search(r"\.zh\.r1-t1-[a-f0-9]{12}\.hymt\.md$", name)
                            for name in self.upload_names))
        titles = [f.get("title") for m, f in self.wire if m == "sendAudio"]
        self.assertIsNone(titles[0])
        self.assertTrue(titles[-1].endswith(b".hymt.mp3"))

        seen = list(self.file_gets)
        self.poll(attach(5, "document", "/pod"))
        self.assertEqual(self.file_gets, seen)
        self.assertEqual(len(self.paid()), 1)

        self.poll(attach(6, "document", "/pod --no-vad"))
        self.assertTrue(any("VAD is pinned" in text for text in self.messages))
        active, = [j for j in records() if not j["asr_preview"]]
        self.assertEqual(active["status"], "Done")
        self.assertTrue(active["vad_default"])
        self.assertEqual(self.file_gets, seen)
        self.assertEqual(len(self.paid()), 1)

    def test_uploaded_audio_recovers_only_from_authentic_metadata_reply(self):
        self.groups("max_audio_input_bytes=100000\n")
        self.cap = 100_000
        topic = 92
        source = (self.root / "input.m4a").read_bytes()
        (self.root / "file-limit").write_text("100000")
        (self.root / "metadata-fixture.json").write_text(json.dumps({"description": "Uploaded description"}))

        def attach(n, caption="", user=23, thread=topic, unique="original-file", reply=None):
            item = group(n, caption, user=user, topic=thread, reply=reply)
            fid = f"attachment_{n}"
            path = f"audio/{fid}.m4a"
            attrs = {"file_id": fid, "file_unique_id": unique, "file_size": len(source)}
            self.files[fid] = {**attrs, "file_path": path}
            self.file_bodies[path] = source
            del item["message"]["text"]
            item["message"]["audio"] = {**attrs, "file_name": "Archive.m4a"}
            item["message"]["caption"] = caption
            return item

        self.interrupt = "Translated episode description ("
        self.poll(attach(1), expected=-signal.SIGKILL)
        quote, = [msg for msg in self.text_messages.values()
                  if msg["text"].startswith("Translated episode description")]
        self.assertIsNone(self.job()["translated_metadata"]["receipts"][-1]["message_id"])
        self.assertEqual([row[0] for row in self.media], ["audio", "document"])
        self.poll()
        self.assertEqual(self.job()["status"], "Failed")
        self.assertIn("reply to it in this topic with the original audio attachment", " ".join(self.messages))
        self.assertEqual(len(self.paid()), 1)
        requests = list(self.file_gets)
        metadata = self.translated_metadata_messages()
        self.assertEqual(len(metadata), 2)

        self.poll(attach(2), attach(3, "/resume", user=24, reply=quote),
                  attach(4, "/resume", thread=topic+1, reply=quote),
                  attach(5, "/resume", unique="different-file", reply=quote),
                  attach(6, reply={**quote, "forward_origin": {}}),
                  attach(7, reply={**quote, "chat": {**quote["chat"], "id": GROUP-1}}))
        self.assertEqual(len(self.jobs()), 1)
        self.assertEqual(self.job()["status"], "Failed")
        self.assertIsNone(self.job()["translated_metadata"]["receipts"][-1]["message_id"])
        self.assertEqual(self.file_gets, requests)
        self.assertEqual(self.translated_metadata_messages(), metadata)
        self.assertEqual(len(self.paid()), 1)
        self.assertEqual(len(self.media), 2)

        self.poll(attach(8, reply=quote))
        self.assertEqual(self.job()["status"], "Done")
        self.assertEqual(self.job()["translated_metadata"]["receipts"][-1]["message_id"],
                         quote["message_id"])
        self.assertEqual(self.translated_metadata_messages(), metadata)
        self.assertEqual([row[0] for row in self.media], ["audio", "document", "document", "audio"])
        self.assertEqual(self.file_gets, requests)
        self.assertEqual(len(self.paid()), 1)

        self.drop_response = "Translated episode description ("
        self.poll(attach(9, "/resend"))
        self.assertEqual(self.job()["status"], "Failed")
        self.assertIsNone(self.job()["translated_metadata"]["receipts"][-1]["message_id"])
        self.poll(attach(10, "/resend"))
        self.assertEqual(self.job()["status"], "Done")
        self.assertEqual(len(self.translated_metadata_messages()), 6)
        self.assertEqual(self.file_gets, requests)
        self.assertEqual(len(self.paid()), 1)

    def original_audio_fixture(self):
        self.groups("max_audio_input_bytes=100000\n")
        self.cap = 100_000
        topic = 92
        source = (self.root / "input.m4a").read_bytes()
        (self.root / "file-limit").write_text("100000")

        def attach(n, caption=""):
            item = group(n, caption, user=23, topic=topic)
            fid = f"initial_audio_{n}"
            path = f"audio/{fid}.m4a"
            attrs = {"file_id": fid, "file_unique_id": "initial-audio", "file_size": len(source)}
            self.files[fid] = {**attrs, "file_path": path}
            self.file_bodies[path] = source
            del item["message"]["text"]
            item["message"]["audio"] = {**attrs, "file_name": "Archive.m4a"}
            item["message"]["caption"] = caption
            return item

        return topic, attach

    def test_uploaded_audio_resend_before_asr_uses_normal_cost_gates(self):
        (self.root/"short-one-speaker").unlink()
        topic, attach = self.original_audio_fixture()
        self.drop_response = "Episode description ("
        self.poll(attach(1))
        self.assertEqual(self.job()["status"], "Failed")
        receipts = self.job()["metadata"]["receipts"]
        self.assertIsNotNone(receipts[0]["message_id"])
        self.assertIsNone(receipts[1]["message_id"])
        (lost,) = [key for key, msg in self.text_messages.items()
                   if msg["text"].startswith("Episode description (")]
        del self.text_messages[lost]  # The mock send had no durable effect at Telegram.
        self.assertFalse(self.paid())
        self.assertFalse(self.ledger())
        self.assertFalse(self.media)
        gets = list(self.file_gets)
        # Reopen a job saved before automatic voice swapping existed.
        legacy = self.job()
        legacy.pop("auto_swap_enabled", None)
        (path,) = (self.state/"jobs").glob("*.json")
        path.write_text(json.dumps(legacy))

        self.extra += "confirm_over_secs=1\n"
        self.poll(attach(2, "/resend"))
        self.assertEqual(self.job()["status"], "AwaitingConfirm")
        self.assertFalse(self.job().get("cached_asr_only", False))
        self.assertFalse(self.paid())
        self.extra += "daily_budget_usd=0\n"
        self.poll(group(3, "/confirm " + self.job()["ticket"], user=23, topic=topic))
        self.assertEqual(self.job()["status"], "AwaitingOwnerApproval")
        self.assertFalse(self.paid())
        self.poll(dm(4, "/approve " + self.job()["ticket"]))
        self.assertEqual(self.job()["status"], "Done")
        self.assertEqual(self.job()["metadata"]["receipts"][0], receipts[0])
        for heading in ("Episode title (", "Episode description ("):
            self.assertEqual(sum(msg["text"].startswith(heading)
                                 for msg in self.text_messages.values()), 1)
        self.assertEqual(self.file_gets, gets)
        self.assertEqual(len(self.paid()), 1)
        self.assertEqual(sum(map(len, self.ledger().values())), 1)
        self.assertEqual([kind for kind, *_ in self.media],
                         ["audio", "document", "document", "audio", "audio"])
        self.assertIn("已交换音色", self.media[-1][1])

    def test_uploaded_audio_resend_preserves_unknown_asr_request(self):
        _, attach = self.original_audio_fixture()
        (self.root / "lose-asr").touch()
        self.poll(attach(1))
        self.assertEqual(self.job()["status"], "Failed")
        pending, = self.data.glob("episodes/*/r1/part-*/request.json")
        request = pending.read_bytes()
        ledger = self.ledger()
        self.assertEqual(len(self.paid()), 1)
        self.assertEqual(sum(map(len, ledger.values())), 1)
        self.poll(attach(2, "/resend"))
        self.assertEqual(self.job()["status"], "Failed")
        self.assertEqual(pending.read_bytes(), request)
        self.assertEqual(self.ledger(), ledger)
        self.assertEqual(len(self.paid()), 1)
        self.assertEqual([kind for kind, *_ in self.media], ["audio"])

    def test_two_speaker_upload_can_resume_and_resend_both_versions(self):
        (self.root/"short-one-speaker").unlink()
        topic, attach = self.original_audio_fixture()
        self.delivery_status = lambda method, fields: (
            403 if method == "sendAudio" and "已交换音色" in fields["caption"].decode() else 200
        )
        self.poll(attach(1))
        self.assertEqual(self.job()["status"], "Failed")
        self.assertEqual(self.job()["stage"], "swapped audio upload")
        self.assertIn("Repost the original audio with /resume", self.messages[-1])
        self.assertEqual([row[0] for row in self.media], ["audio", "document", "document", "audio"])
        original = next(m for m in self.audio_messages.values() if " 中文配音 " in m["caption"])
        self.poll(group(2, "/swapvoices", topic=topic, reply=original))
        self.assertIn("Repost the original audio with /resume", self.messages[-1])
        self.assertEqual(len(self.jobs()), 1)
        self.assertEqual(len(self.media), 4)
        gets = list(self.file_gets)
        before = self.calls()
        self.delivery_status = lambda *_: 200
        self.poll(attach(3, "/resume"))
        self.assertEqual(self.job()["status"], "Done")
        self.assertEqual(self.file_gets, gets)
        self.assertEqual([row[0] for row in self.media],
                         ["audio", "document", "document", "audio", "audio"])
        self.assertIn("已交换音色", self.media[-1][1])
        self.assertTrue(all(m["message_thread_id"] == topic for m in self.audio_messages.values()))
        self.poll(attach(4, "/resend"))
        self.assertEqual(self.job()["status"], "Done")
        self.assertEqual(len(self.media), 10)
        self.assertTrue(all(isinstance(row[2], str) for row in self.media[5:]))
        self.assertFalse(any(row[0] in ("elevenlabs", "hymt", "md2audio")
                             for row in self.calls()[len(before):]))

    def test_multichannel_approval_and_ledger_use_both_tracks(self):
        self.groups('confirm_over_secs=1\nasr_usd_per_hour=3600\ndaily_budget_usd=20\n')
        self.top = "[asr]\nmulti_channel=2\n"
        original = self.root/"input.m4a"
        alternate = self.root/"stereo.m4a"
        subprocess.run(["ffmpeg", "-v", "error", "-i", original, "-f", "lavfi", "-i",
                        "sine=duration=4", "-filter_complex", "amerge=inputs=2",
                        "-c:a", "aac", alternate], check=True)
        alternate.replace(original)
        self.poll(group(1))
        waiting = self.job()
        self.assertEqual(waiting["status"], "AwaitingConfirm")
        self.assertTrue(7.9 < waiting["quoted_usd"] < 8.2)
        self.assertFalse(self.paid())
        self.poll(group(2, "/confirm " + waiting["ticket"]))
        self.assertEqual(self.job()["status"], "Done")
        self.assertEqual(len(self.paid()), 1)
        self.assertAlmostEqual(sum(sum(day.values()) for day in self.ledger().values()),
                               waiting["quoted_usd"], places=5)

    def test_auto_swap_resumes_split_uploads_with_the_original_casting(self):
        (self.root/"short-one-speaker").unlink()
        self.groups('voices=["zh-CN-YunyangNeural","TW_zh-TW-HsiaoChenNeural"]\n')
        self.top = "retain_audio=false\n"
        self.cap = 14000
        topic = 97
        source = self.root/"tts.mp3"
        alternate = self.root/"alternate.mp3"
        subprocess.run(["ffmpeg", "-v", "error", "-i", source, "-af", "volume=0.6",
                        "-c:a", "libmp3lame", "-b:a", "48k", alternate], check=True)
        cache = self.root / ".cache/pod2notion/telegram/unsplit"
        preserved = []
        rejected_oversize = []

        def reject_second(method, fields):
            if method == "sendAudio":
                caption = fields["caption"].decode()
                if "已交换音色" in caption:
                    if not rejected_oversize:
                        rejected_oversize.append(caption)
                        return 413
                    if " (1/" in caption:
                        preserved.extend(cache.glob("*/*swapped*.mp3"))
                    if " (2/" in caption:
                        return 403
                elif " 中文配音 " in caption and alternate.exists():
                    alternate.replace(source)
            return 200

        self.delivery_status = reject_second
        self.poll(group(1, topic=topic))
        self.assertEqual(self.job()["status"], "Failed")
        self.assertEqual(self.job()["stage"], "swapped audio upload")
        self.assertTrue(self.job()["auto_swap"]["smaller"])
        self.assertNotIn("Speech", self.job()["smaller"])
        swap_card = self.job()["progress_id"]
        self.assertIn("/resume URL", self.text_messages[GROUP, swap_card]["text"])
        self.assertEqual(len(preserved), 1)
        self.assertEqual(preserved[0].read_bytes(), source.read_bytes())

        def original_parts():
            return [m for m in self.audio_messages.values()
                    if " 中文配音 " in m["caption"] and "已交换音色" not in m["caption"]]

        replies = original_parts()
        self.assertGreater(len(replies), 1)
        self.assertEqual(len(self.job()["cast_messages"]), len(replies))
        self.groups('language="en"\nsingle_voice=true\n')
        before = len(self.wire)
        self.poll(group(2, "/swapvoices@FixtureBot", user=99, topic=topic, reply=replies[0]),
                  group(3, "/swapvoices", topic=topic+1, reply=replies[0]),
                  group(4, "/swapvoices", topic=topic, reply=dict(replies[0], forward_origin={})))
        self.assertFalse(any(m == "sendMessage" for m, _ in self.wire[before:]))
        self.poll(group(5, "/swapvoices", topic=topic, reply=replies[-1]))
        self.assertEqual(len(self.jobs()), 1)
        self.assertEqual(self.messages[-1], "Send /resume URL to continue the alternate audio.")

        self.delivery_status = lambda *_: 200
        resumed = len(self.wire)
        self.poll(group(6, "/resume@FixtureBot " + URL, topic=topic))
        self.assertEqual(self.job()["status"], "Done")
        self.assertEqual(original_parts(), replies)
        self.assertFalse(list((self.data/"episodes").glob("*/download/*.m4a")))
        self.assertNotEqual(self.job()["progress_id"], swap_card)
        self.assert_retry_card(resumed, 1006, topic)
        files = [name for name in self.upload_names if ".swapped." in name]
        self.assertGreater(len(files), 1)
        sent = [m["caption"] for m in self.audio_messages.values() if any(label in m["caption"] for label in ("Swapped voices", "已交换音色"))]
        self.assertEqual(len(sent), len(set(sent)))
        self.assertEqual(len(files), len(sent) + 2)  # The 413 and failed second part are the only extra attempts.
        self.assertTrue(all(name.startswith("zh YouTube Episode_5iSl7R6DtaE.zh.") for name in files))
        self.assertTrue(all(re.search(r"\.swapped\.part\d+-of-\d+\.hymt\.mp3$", name) for name in files))
        swapped_titles = [f["title"].decode() for m, f in self.wire
                          if m == "sendAudio" and ".swapped" in f.get("title", b"").decode()]
        self.assertTrue(all(".swapped.part" in title for title in swapped_titles))
        self.assertEqual(len(swapped_titles), len(files))
        baseline, synthesis = [row for row in self.calls() if row[0] == "md2audio"]
        voices = Path(synthesis[synthesis.index("--speaker-config") + 1]).read_text()
        self.assertIn('[speakers.Voice1]\nvoice = "zh-TW-HsiaoChenNeural"', voices)
        self.assertIn('[speakers.Voice2]\nvoice = "zh-CN-YunyangNeural"', voices)
        self.assertEqual(Path(baseline[-1]).read_bytes(), Path(synthesis[-1]).read_bytes())
        completion = next(m for m in self.status_messages() if m["text"] == "Completed.")
        self.poll(group(7, "/swapvoices", topic=topic, reply=completion))
        self.assertEqual(len(self.jobs()), 1)
        self.assertTrue(any("already been delivered" in m for m in self.messages))
        self.assertEqual(len(self.paid()), 1)

    def test_waiting_primaries_precede_swaps_and_restart_does_not_replay(self):
        (self.root/"short-one-speaker").unlink()
        self.poll(update(1), update(2, OTHER))
        speech = [label for kind, label, *_ in self.media if kind == "Speech"]
        self.assertEqual(["已交换音色" in label for label in speech], [False, False, True, True])
        self.assertEqual(len(self.paid()), 2)
        path = next(p for p in (self.state/"jobs").glob("*.json")
                    if json.loads(p.read_text())["update"] == 1)
        job = json.loads(path.read_text())
        self.assertTrue(job["auto_swap"]["deferred"])
        # Simulate a restart after recording all alternate parts, before completion.
        job.update(status="Pending", stage="swapped TTS")
        job["auto_swap"]["delivered"] = False
        path.write_text(json.dumps(job))
        before = list(self.media)
        calls = [r[0] for r in self.calls() if r[0] in ("yt-dlp","elevenlabs","hymt","md2audio")]
        self.poll()
        self.assertEqual(self.media, before)
        self.assertEqual(calls, [r[0] for r in self.calls() if r[0] in ("yt-dlp","elevenlabs","hymt","md2audio")])
        self.assertEqual(json.loads(path.read_text())["status"], "Done")

    def test_new_arrival_overtakes_queued_alternate_once(self):
        self.extra = f"owner_user_id={ME}\nmax_pending_per_user=1\n"
        (self.root/"short-one-speaker").unlink()
        batches = iter([[update(1)], [update(2, OTHER)], []])
        def response(offset):
            batch = next(batches, None)
            return (503, []) if batch is None else (200, batch)
        self.poll_response = response
        self.poll(continuous=True, expected=1)
        self.assertEqual([f["timeout"] for m,f in self.wire if m=="getUpdates"][:3], [30,0,0])
        self.assertEqual(["已交换音色" in label for kind,label,*_ in self.media if kind == "Speech"],
                         [False,False,True,True])
        self.assertEqual(len(self.paid()), 2)
        self.assertTrue(all(job["status"] == "Done" for job in self.jobs()))

    def test_saturated_swap_queue_drains_before_polling_again(self):
        (self.root/"short-one-speaker").unlink()
        self.extra = "max_queued=1\n"
        batches = iter([[update(1)], [update(2, OTHER)]])
        def response(offset):
            batch = next(batches, None)
            return (503, []) if batch is None else (200, batch)
        self.poll_response = response
        self.poll(continuous=True, expected=1)
        self.assertFalse(any("Queue full" in line for line in self.messages))
        self.assertEqual(["已交换音色" in label for kind,label,*_ in self.media if kind == "Speech"],
                         [False,True,False,True])
        self.assertEqual(len(self.paid()), 2)

    def test_two_speakers_get_both_versions_before_notion_publication(self):
        (self.root/"short-one-speaker").unlink()
        self.extra = f'notion_parent="page:{"1"*32}"\n'
        (self.root/"pages").write_text(json.dumps({"1"*32: {"id":"1"*32}}))
        publisher = self.bin/"ntn"
        target = publisher.readlink()
        publisher.unlink()
        self.poll(update(1))
        self.assertEqual(self.job()["stage"], "publication")
        self.assertEqual(self.job()["status"], "Failed")
        self.assertEqual([row[0] for row in self.media],
                         ["OriginalAudio", "Transcript", "Translation", "Speech", "Speech"])
        self.assertTrue(self.media[-1][1].endswith("已交换音色"))
        publisher.symlink_to(target)
        before = list(self.media)
        self.poll(update(2, "/resume " + URL))
        self.assertEqual(self.job()["status"], "Done")
        self.assertEqual(self.media, before)
        self.assertEqual(len(self.paid()), 1)
        self.assertEqual(sum(row[0] == "md2audio" for row in self.calls()), 2)

    def test_manual_request_waits_for_the_original_audio_delivery(self):
        (self.root/"short-one-speaker").unlink()
        self.groups()
        self.cap = 14000
        topic = 97
        self.delivery_status = lambda method, fields: (
            403 if method == "sendAudio" and " 中文配音 (2/" in fields["caption"].decode() else 200
        )
        self.poll(group(1, topic=topic))
        self.assertEqual(self.job()["status"], "Failed")
        self.assertEqual(self.job()["stage"], "Speech upload")
        self.assertFalse(any("已交换音色" in row[1] for row in self.media))
        reply = next(m for m in self.audio_messages.values() if " 中文配音 (1/" in m["caption"])
        self.poll(group(2, "/swapvoices", topic=topic, reply=reply))
        self.assertEqual(len(self.jobs()), 1)
        self.assertEqual(self.messages[-1], "Send /resume URL to continue the alternate audio.")
        self.assertFalse(any("已交换音色" in row[1] for row in self.media))

        self.delivery_status = lambda *_: 200
        self.poll(group(3, "/resume " + URL, topic=topic))
        self.assertEqual(self.job()["status"], "Done")
        versions = [row[1] for row in self.media if " 中文配音 " in row[1]]
        first_swap = next(i for i, line in enumerate(versions) if "已交换音色" in line)
        self.assertGreater(first_swap, 1)
        self.assertTrue(all("已交换音色" in line for line in versions[first_swap:]))
        self.assertEqual(len(versions), len(set(versions)))
        self.assertEqual(sum(row[0] == "md2audio" for row in self.calls()), 2)
        self.assertEqual(len(self.paid()), 1)

    def test_original_topic_already_has_the_alternate_after_a_resend_elsewhere(self):
        (self.root/"short-one-speaker").unlink()
        self.groups()
        topic = 97
        self.poll(group(1, topic=topic))
        old = next(m for m in self.audio_messages.values()
                   if " 中文配音 " in m["caption"] and "已交换音色" not in m["caption"])
        self.poll(group(2, "/resend " + URL, topic=topic+1))
        self.assertEqual(self.job()["status"], "Done")
        self.assertEqual(self.job()["topic"], topic+1)
        before = list(self.media)
        self.poll(group(3, "/swapvoices", topic=topic, reply=old))
        self.assertEqual(len(self.jobs()), 1)
        self.assertEqual(self.media, before)
        self.assertEqual(self.messages[-1], "Swapped audio has already been delivered in this topic.")
        self.assertEqual(len(self.paid()), 1)

    def test_manual_swap_can_still_deliver_audio_for_an_older_job(self):
        (self.root/"short-one-speaker").unlink()
        self.groups('voices=["zh-CN-YunyangNeural","TW_zh-TW-HsiaoChenNeural"]\n')
        self.top = "retain_audio=false\n"
        self.cap = 14000
        topic = 97
        self.poll(group(1, topic=topic))
        job = self.job()
        self.assertEqual(job["status"], "Done")
        self.assertFalse(list((self.data/"episodes").glob("*/download/*.m4a")))
        # Model a pre-automation deployment with its original receipts and no synthesized alternate.
        (episode,) = (self.data/"episodes").iterdir()
        (swapped_cache,) = episode.glob("r*/translations/*/t*/swapped")
        shutil.rmtree(swapped_cache)
        shutil.rmtree(episode/"delivery/swapped")
        del job["auto_swap"]
        job.pop("auto_swap_enabled", None)
        job.update(status="Failed", stage="publication")
        job["sent"] = [receipt for receipt in job["sent"] if ".swapped." not in receipt["filename"]]
        for receipt in job["cast_messages"]:
            receipt.pop("alternate_delivered", None)
        (path,) = (self.state/"jobs").glob("*.json")
        path.write_text(json.dumps(job))
        reply = next(m for m in self.audio_messages.values()
                     if " 中文配音 " in m["caption"] and "已交换音色" not in m["caption"])
        before = len(self.media)
        calls = self.calls()
        self.groups('language="en"\nsingle_voice=true\n')
        self.delivery_status = lambda method, fields: (
            403 if method == "sendAudio" and " (2/" in fields["caption"].decode() else 200
        )
        self.poll(group(2, "/swapvoices", topic=topic, reply=reply))
        self.assertEqual([j["status"] for j in self.jobs()], ["Failed", "Failed"])
        self.assertEqual(len(self.media), before + 1)
        synthesis, = [row for row in self.calls()[len(calls):] if row[0] == "md2audio"]
        voices = Path(synthesis[synthesis.index("--speaker-config") + 1]).read_text()
        self.assertIn('[speakers.Voice1]\nvoice = "zh-TW-HsiaoChenNeural"', voices)
        self.assertIn('[speakers.Voice2]\nvoice = "zh-CN-YunyangNeural"', voices)
        after_synthesis = self.calls()
        self.delivery_status = lambda *_: 200
        self.poll(group(3, "/swapvoices", topic=topic, reply=reply))
        self.assertCountEqual([j["status"] for j in self.jobs()], ["Failed", "Done"])
        captions = [row[1] for row in self.media[before:]]
        self.assertGreater(len(captions), 1)
        self.assertTrue(all("已交换音色" in caption for caption in captions))
        self.assertEqual(len(captions), len(set(captions)))
        self.assertFalse(any(row[0] in ("elevenlabs", "hymt", "md2audio")
                             for row in self.calls()[len(after_synthesis):]))
        after_manual = list(self.media)
        self.poll(group(4, "/resume " + URL, topic=topic))
        self.assertTrue(all(j["status"] == "Done" for j in self.jobs()))
        self.assertEqual(self.media, after_manual)
        self.poll(group(5, "/resend " + URL, topic=topic))
        self.assertTrue(all(j["status"] == "Done" for j in self.jobs()))
        self.assertTrue(any("已交换音色" in row[1] for row in self.media[len(after_manual):]))
        self.assertEqual(len(self.paid()), 1)

    def test_episode_metadata_receipts_recover_and_resend_full_text(self):
        self.groups()
        topic = 91
        title = " 標題 🦦 " * 93
        source = (" <b>節目</b> *_* 🦦\nhttps://example.org/" + "x" * 4767
                  + "\r\n" + "延伸閱讀🦦" * 1100 + "\t\\u{d}\n ")
        (self.root/"metadata-fixture.json").write_text(json.dumps({"title": title, "description": source}))
        self.interrupt = "Episode description (1/"
        self.poll(group(1, topic=topic), expected=-signal.SIGKILL)
        receipts = self.job()["metadata"]["receipts"]
        self.assertEqual(len(receipts), 2)
        self.assertTrue(receipts[0]["message_id"])
        self.assertIsNone(receipts[1]["message_id"])
        self.assertFalse(self.media)
        self.assertFalse(self.paid())
        quote = next(m for m in self.text_messages.values() if m["text"].startswith("Episode description"))
        self.poll(group(1, topic=topic))
        self.assertEqual(self.job()["status"], "Failed")
        self.assertEqual(len(self.metadata_messages()), 2)
        self.poll(group(2, "/resume " + URL, topic=topic, reply=dict(quote, forward_origin={})),
                  group(3, "/resume " + URL, topic=topic + 1, reply=quote),
                  group(4, "/resume " + URL, topic=topic, reply=quote, user=24))
        self.assertFalse(self.media)
        self.assertEqual(len(self.metadata_messages()), 2)
        self.poll(group(5, "/resume " + URL, topic=topic, reply=quote))
        self.assertEqual(self.job()["status"], "Done")
        sent = self.metadata_messages()
        self.assertGreaterEqual(len(sent), 4)
        self.assertEqual(sent[0]["text"].split("\n", 1)[1][:-2], title)
        expected = source.replace("\\", "\\\\").replace("\r", r"\u{d}").replace("\t", r"\u{9}")
        self.assertEqual("".join(row["text"].split("\n", 1)[1][:-2] for row in sent[1:]), expected)
        for row in sent:
            self.assertLessEqual(len(row["text"].encode("utf-16-le")) // 2, 4096)
            self.assertNotIn("parse_mode", row)
            self.assertEqual(row["chat_id"], GROUP)
            self.assertEqual(row["message_thread_id"], topic)
            self.assertTrue(row["link_preview_options"]["is_disabled"])
        self.assertEqual([row["reply_parameters"]["message_id"] for row in sent],
                         [1001, 1001] + [1005] * (len(sent) - 2))
        receipts = self.job()["metadata"]["receipts"]
        self.assertEqual(len(receipts), len(sent))
        self.assertEqual(receipts[1]["message_id"], quote["message_id"])
        self.assertEqual(len({r["digest"] for r in receipts}), len(sent))
        calls = self.calls()
        self.poll(group(6, "/pod " + URL, topic=topic))
        self.assertEqual(len(self.metadata_messages()), 2 * len(sent))
        self.poll(group(7, "/resend " + URL, topic=topic))
        self.assertEqual(len(self.metadata_messages()), 3 * len(sent))
        self.assertNotEqual(receipts[0]["digest"], self.job()["metadata"]["receipts"][0]["digest"])
        self.assertEqual(self.calls(), calls)
        self.assertEqual(len(self.paid()), 1)

    def test_repeat_url_replays_cached_asr_and_refreshes_the_same_notion_page(self):
        self.groups('notion_parent="workspace"\ngroup_notion_publish=true\n')
        topic = 96
        title = "Hinton on AI"
        description = "A discussion about AI. " * 250
        (self.root/"metadata-fixture.json").write_text(json.dumps({"title": title, "description": description}))
        self.poll(group(1, topic=topic))
        self.assertEqual(self.job()["status"], "Done")
        ep, = (self.data/"episodes").iterdir()
        canonical = ep/"r1/transcript.original.md"
        expected_markdown = canonical.read_bytes()
        stale_markdown = expected_markdown.replace(b"second line", b"stale local transcript")
        self.assertNotEqual(expected_markdown, stale_markdown)
        canonical.write_bytes(stale_markdown)
        page_file = ep/"notion/page.json"
        page = json.loads(page_file.read_text())
        page_url = page["url"]
        blocks_file = self.root/"blocks"
        expected_blocks = json.loads(blocks_file.read_text())
        stale_blocks = json.loads(blocks_file.read_text())
        row = next(row for row in stale_blocks if row["type"] == "paragraph")
        run = row["paragraph"]["rich_text"][0]
        run["plain_text"] = run["text"]["content"] = "Previous Notion content"
        blocks_file.write_text(json.dumps(stale_blocks))
        raw = ep/"r1/part-0000/asr.raw.json"
        expected_raw = raw.read_bytes()
        before_calls = [r for r in self.calls() if r[0] in ("elevenlabs", "hymt", "md2audio")]
        n = len(self.media)
        translated = self.translated_metadata_messages()
        replay = group(2, "/pod https://www.youtube.com/watch?v=5iSl7R6DtaE&t=40", topic=topic)
        self.poll(replay)
        self.assertEqual(self.job()["status"], "Done")
        self.assertTrue(self.job()["cached_asr_only"])
        self.assertEqual(canonical.read_bytes(), expected_markdown)
        self.assertEqual(raw.read_bytes(), expected_raw)
        self.assertEqual(json.loads(page_file.read_text())["id"], page["id"])
        self.assertEqual(len(json.loads((self.root/"pages").read_text())), 1)
        self.assertEqual(json.loads(blocks_file.read_text()), expected_blocks)
        self.assertEqual([r for r in self.calls() if r[0] in ("elevenlabs", "hymt", "md2audio")], before_calls)
        self.assertEqual([m[0] for m in self.media[n:]], ["OriginalAudio", "Transcript", "Translation", "Speech"])
        self.assertTrue(all(isinstance(m[2], str) for m in self.media[n:]))
        delivered = self.translated_metadata_messages()[len(translated):]
        self.assertEqual(delivered[0]["text"].split("\n", 1)[1][:-2], "zh " + title)
        self.assertEqual("".join(m["text"].split("\n", 1)[1][:-2] for m in delivered[1:]),
                         "zh " + description.rstrip())
        self.assertTrue(all(m["message_thread_id"] == topic for m in delivered))
        completions = [m for m in self.status_messages() if m["text"] == "Completed.\n" + page_url]
        self.assertEqual(len(completions), 2)
        self.assertEqual(completions[-1]["message_thread_id"], topic)
        self.poll(replay)
        self.assertEqual(len(self.media), n + 4)
        self.assertEqual(len(self.paid()), 1)
        # A queued replay must stay non-billable if its cache disappears before execution.
        job_file, = (self.state/"jobs").glob("*.json")
        job_file.write_text(json.dumps(dict(self.job(), status="Pending")))
        raw.unlink()
        self.poll()
        self.assertEqual(self.job()["status"], "Failed")
        self.assertEqual(len(self.media), n + 4)
        self.assertEqual(len(self.paid()), 1)

    def test_bot_does_not_publish_outside_its_configured_notion_parent(self):
        self.write_config()
        self.call("ingest", URL, "--no-notion", "-o", str(self.root/"export"))
        ep, = (self.data/"episodes").iterdir()
        # A previous invocation recorded its destination before a page could be created.
        (ep/"destination.json").write_text(json.dumps("workspace"))
        private_parent = "1" * 32
        (self.root/"pages").write_text(json.dumps({private_parent: {"id": private_parent}}))
        self.groups(f'notion_parent="page:{private_parent}"\ngroup_notion_publish=true\n')
        result = self.poll(group(1))
        self.assertEqual(self.job()["status"], "Done", result.stderr)
        page = json.loads((ep/"notion/page.json").read_text())
        self.assertEqual(page["parent"], {"page_id": private_parent})
        before = [row for row in self.calls() if row[0] == "ntn"]
        self.groups('notion_parent="workspace"\ngroup_notion_publish=true\n')
        self.poll(group(2, "/pod " + URL))
        self.assertEqual(self.job()["status"], "Failed")
        self.assertEqual(self.job()["stage"], "publication")
        self.assertEqual([row for row in self.calls() if row[0] == "ntn"], before)
        self.assertEqual(json.loads((ep/"notion/page.json").read_text())["id"], page["id"])
        self.assertEqual(len(self.paid()), 1)

    def test_translated_metadata_receipt_resumes_in_same_topic(self):
        self.groups()
        topic = 92
        (self.root/"metadata-fixture.json").write_text(json.dumps({"description": "Original description"}))
        self.interrupt = "Translated episode description ("
        self.poll(group(1, topic=topic), expected=-signal.SIGKILL)
        job = self.job()
        self.assertTrue(all(r["message_id"] for r in job["metadata"]["receipts"]))
        self.assertIsNone(job["translated_metadata"]["receipts"][-1]["message_id"])
        self.assertEqual([m[0] for m in self.media], ["OriginalAudio", "Transcript"])
        quote = next(message for message in self.text_messages.values()
                     if message["text"].startswith("Translated episode description"))
        self.poll(group(1, topic=topic))
        self.assertEqual(self.job()["status"], "Failed")
        self.poll(group(2, "/resume " + URL, topic=topic, reply=quote))
        self.assertEqual(self.job()["status"], "Done")
        self.assertEqual(len(self.translated_metadata_messages()), 2)
        self.assertEqual([m[0] for m in self.media], ["OriginalAudio", "Transcript", "Translation", "Speech"])
        self.assertEqual(len(self.paid()), 1)

    def test_episode_metadata_definite_rejection_resumes_missing_description(self):
        def reject(method, fields):
            if method == "sendMessage" and fields["text"].startswith("Episode description"):
                return 400
            return 200
        self.delivery_status = reject
        self.poll(update(1))
        self.assertEqual(self.job()["status"], "Failed")
        self.assertFalse(self.paid())
        self.assertEqual(len(self.job()["metadata"]["receipts"]), 1)
        self.delivery_status = lambda *_: 200
        self.poll(update(2, "/resume " + URL))
        self.assertEqual(self.job()["status"], "Done")
        sent = self.metadata_messages()
        self.assertEqual(len(sent), 3)
        self.assertEqual(sent[1], sent[2])
        self.assertIn("No description was provided by the source.", sent[2]["text"])
        self.assertEqual(len(self.paid()), 1)

    def test_idle_poller_resumes_legacy_job_in_new_update_sequence(self):
        (self.root/"lose-audio").touch()
        self.poll(update(900))
        self.assertEqual(self.job()["status"], "Failed")
        self.assertEqual(len(self.media), 3)
        # Start the live loop with the previous release's scalar cursor and untagged job.
        cursor = self.state/"offset"
        cursor.write_text("901")
        job_path = next((self.state/"jobs").glob("*.json"))
        job = self.job()
        job.pop("epoch", None)
        job_path.write_text(json.dumps(job))
        offsets = []
        def response(offset):
            offsets.append(offset)
            if len(offsets) == 1:
                idle = time.time() - 8*24*3600
                os.utime(cursor, (idle, idle))
                return 200, []
            if len(offsets) == 2:
                # An unauthorized repost and command must leave the failed job alone.
                self.assertEqual(self.job()["status"], "Failed")
                batch = [update(3, user=99), update(4, "/resume " + URL, user=99)]
            elif len(offsets) == 3:
                self.assertEqual(self.job()["status"], "Failed")
                batch = [update(5, "/resume " + URL)]
            elif len(offsets) == 4:
                # Recheck before a rate-limited HTTP retry too.
                saved = json.loads(cursor.read_text())
                saved["received_at"] -= 8*24*3600
                cursor.write_text(json.dumps(saved))
                return 429, []
            else:
                return 503, []  # end this foreground poller deterministically
            return 200, [u for u in batch if u["update_id"] >= offset]

        self.poll_response = response
        self.poll(continuous=True, expected=1)
        self.assertEqual(offsets, [901, 0, 5, 6, 0])
        self.assertEqual(self.job()["status"], "Done")
        self.assertEqual([m[0] for m in self.media], ["OriginalAudio", "Transcript", "Translation", "Speech"])
        self.assertEqual(len(self.paid()), 1)

    def test_resend_after_idle_and_replay_before_cursor_commit(self):
        self.poll(update(700, message_id=5000))
        cursor = self.state/"offset"
        # A new sequence can even start with the same ID as a completed job.
        saved = json.loads(cursor.read_text())
        saved["received_at"] -= 8*24*3600
        cursor.write_text(json.dumps(saved))
        offsets = []
        def after_idle(offset):
            offsets.append(offset)
            if offset == 0:
                return 200, [update(700, "/resend " + URL, message_id=5001)]
            self.assertEqual(offset, 701)
            self.assertEqual(self.wire[-1][1]["limit"], 1)
            self.assertEqual(self.wire[-1][1]["timeout"], 0)
            # The confirming request must not process or acknowledge this reply.
            return 200, [update(701, "/resend " + URL, message_id=5002)]
        self.poll_response = after_idle
        self.poll()
        self.assertEqual(offsets, [0, 701])
        self.assertEqual(len(self.media), 8)
        self.assertTrue(all(isinstance(m[2], str) for m in self.media[4:]))

        # Restore the cursor from before an accepted command, leaving its durable job untouched.
        before_ack = cursor.read_bytes()
        self.poll_response = None
        self.poll(update(701, "/resend " + URL, message_id=5002))
        self.assertEqual(len(self.media), 12)
        cursor.write_bytes(before_ack)
        self.poll(update(701, "/resend " + URL, message_id=5002))
        self.assertEqual(len(self.media), 12)
        self.assertEqual(len(self.paid()), 1)

    def test_ranked_sharing_is_default_and_fixed_per_speaker(self):
        import tomllib

        (self.root/"short").unlink()
        (self.root/"split-speakers").touch()
        voices = ["zh-CN-YunyangNeural", "zh-TW-HsiaoChenNeural"]
        self.extra = f"voices={json.dumps(voices)}\n"
        (self.root/"lose-audio").touch()
        self.poll(update(1))
        self.assertEqual(self.job()["stage"], "TTS")
        delivered = [row[0] for row in self.media]

        def cast():
            call = [row for row in self.calls() if row[0] == "md2audio"][-1]
            return tomllib.loads(Path(call[call.index("--speaker-config") + 1]).read_text())["speakers"]

        first = cast()
        self.assertEqual([first[f"Voice{i}"]["voice"] for i in range(1, 5)], [voices[1]] * 3 + [voices[0]])
        self.extra = f"voices={json.dumps(voices[::-1])}\nrandom_reuse_policy='threshold'\nprincipal_speaker_min_share=1.0\n"
        self.poll(update(2, "/resume " + URL))
        self.assertEqual(self.job()["status"], "Done")
        self.assertEqual(cast(), first)
        self.assertEqual([row[0] for row in self.media], delivered + ["Speech"])
        self.assertEqual(len(self.paid()), 1)

        self.extra = f"voices={json.dumps(voices)}\nrandom_reuse=false\n"
        failed = self.poll(update(3, OTHER))
        self.assertIn("4 speakers, 2 distinct voices", failed.stderr)
        self.assertEqual([j["stage"] for j in self.jobs() if j["status"] == "Failed"], ["TTS"])
        self.assertIn("/resume --random-reuse", self.messages[-1])
        self.poll(update(4, "/resume --single-voice " + OTHER))
        self.assertTrue(all(j["status"] == "Done" for j in self.jobs()))
        single = [row for row in self.calls() if row[0] == "md2audio"][-1]
        self.assertEqual(single[single.index("--voice") + 1], voices[0])
        self.assertNotIn("--multi-speaker", single)
        self.assertEqual(len(self.paid()), 2)

        before = list(self.requests)
        for local in ("false", "true"):
            self.extra = f"random_reuse=true\nsingle_voice=true\nlocal_tts={local}\n"
            self.assertIn("random_reuse", self.poll(expected=1).stderr)
        self.assertEqual(self.requests, before)

    def test_uploaded_audio_voice_shortage_recovers_from_caption(self):
        self.cap = 2_000_000
        self.extra = 'voices=["zh-CN-YunyangNeural"]\nrandom_reuse=false\nmax_audio_input_bytes=2000000\n'
        (self.root / "file-limit").write_text("2000000")
        (self.root / "short").unlink()
        (self.root / "split-speakers").touch()
        data = (self.root / "input.m4a").read_bytes()
        self.file_bodies["audio/input.m4a"] = data
        attrs = {"file_id": "audio-shortage", "file_unique_id": "audio-shortage",
                 "file_name": "input.m4a", "file_size": len(data)}
        self.files["audio-shortage"] = {**attrs, "file_path": "audio/input.m4a"}

        def upload(n, caption):
            update_with_audio = update(n, message_id=1000 + n)
            msg = update_with_audio["message"]
            del msg["text"]
            msg.update(audio=attrs, caption=caption)
            return update_with_audio

        self.poll(upload(1, "/pod"))
        self.assertEqual(self.job()["stage"], "TTS")
        self.assertIn("Repost the same audio with /resume --random-reuse", self.messages[-1])
        count = len(self.paid())
        seen = list(self.file_gets)
        cached, = (self.data / "episodes").glob("*/download/*.m4a")
        cached.unlink()
        self.poll(upload(2, "/resume --random-reuse"))
        self.assertEqual(self.job()["status"], "Done")
        self.assertEqual(len(self.paid()), count)
        self.assertEqual(self.file_gets, seen)

    def test_provider_pool_is_validated_and_pinned_across_resumes_and_swap(self):
        import tomllib

        (self.root/"short-one-speaker").unlink()
        provider = self.root / "provider.toml"
        preset = ("schema_version=2\n[providers.hq]\nprofile='preset'\n"
                  "base_url='http://127.0.0.1:1'\nmodel='synthetic-model'\nmodel_revision='fixture-v1'\n")
        provider.write_text(preset)
        voices = self.root / "aliases.toml"
        voices.write_text("schema_version=2\n[speakers.Host]\nvoice='zh-CN-YunyangNeural'\n"
                          "[speakers.Guest]\nprovider='hq'\nvoice='local-guest'\n")
        self.extra = (f"[telegram.external_voices]\ntts_provider_config='{provider}'\n"
                      f"tts_voice_catalog='{voices}'\nvoice_alias=['Host','Guest']\n")

        (self.root / "incompatible-md2audio").touch()
        self.poll(update(1, message_id=1001))
        self.assertEqual(self.job()["stage"], "TTS")
        self.assertFalse(any(row[:2] == ["md2audio", "synth"] for row in self.calls()))
        (self.root / "incompatible-md2audio").unlink()
        (self.root / "lose-audio").touch()
        self.poll(update(2, "/resume " + URL, message_id=1002))
        self.assertEqual(self.job()["stage"], "TTS")

        def synths():
            return [row for row in self.calls() if row[:2] == ["md2audio", "synth"]]

        attempt, = synths()
        first = tomllib.loads(Path(attempt[attempt.index("--speaker-config") + 1]).read_text())
        self.assertNotIn("--local-tts", attempt)
        self.assertEqual(first["speakers"]["Voice1"]["provider"], "edge")
        self.assertEqual(first["speakers"]["Voice2"], {"provider":"hq", "voice":"local-guest"})
        self.assertEqual(first["schema_version"], 2)

        provider.write_text(preset.replace("fixture-v1", "fixture-v2"))
        failed = self.poll(update(3, "/resume " + URL, message_id=1003))
        self.assertIn("restore the pinned config", failed.stderr)
        self.assertEqual(len(synths()), 1)
        provider.write_text(preset)
        self.poll(update(4, "/resume " + URL, message_id=1004))
        self.assertEqual(self.job()["status"], "Done")
        self.assertEqual(len(self.paid()), 1)
        self.assertEqual(len(synths()), 3)
        self.assertEqual(self.job()["casting"]["qualified"]["bindings"][1]["voice"], "local-guest")
        reply = next(m for m in self.audio_messages.values() if " 中文配音 " in m["caption"])
        request = update(5, "/swapvoices", message_id=1005)
        request["message"]["reply_to_message"] = reply
        self.poll(request)
        self.assertEqual(len(synths()), 3)
        swapped = synths()[-1]
        swapped_config = tomllib.loads(Path(swapped[swapped.index("--speaker-config") + 1]).read_text())
        self.assertEqual(swapped_config["speakers"]["Voice1"], first["speakers"]["Voice2"])
        self.assertEqual(swapped_config["speakers"]["Voice2"], first["speakers"]["Voice1"])
        self.assertEqual(len(self.paid()), 1)

    def test_resume_voice_override_can_recover_after_switching_to_local_tts(self):
        (self.root/"short").unlink()
        (self.root/"split-speakers").touch()
        self.extra = 'voices=["zh-CN-YunyangNeural"]\nrandom_reuse=false\n'
        self.poll(update(1))
        (self.root/"lose-audio").touch()
        self.poll(update(2, "/resume --random-reuse " + URL))
        self.assertEqual(self.job()["stage"], "TTS")
        delivered = [row[0] for row in self.media]

        self.extra = "single_voice=true\nlocal_tts=true\n"
        self.poll(update(3, "/resume " + URL))
        self.assertEqual(self.job()["stage"], "TTS")
        retry = self.messages[-1].splitlines()[-1]
        self.assertEqual(retry, "/resume --single-voice " + self.job()["url"])
        self.poll(update(4, retry))
        self.assertEqual(self.job()["status"], "Done")
        self.assertEqual([row[0] for row in self.media], delivered + ["Speech"])
        self.assertEqual(len(self.paid()), 1)

    def test_incremental_resume_and_resend(self):
        (self.root/"hymt-translations.json").write_text(json.dumps({"YouTube Episode": "回望/未来:\n新机遇?"}))
        translated = "回望⧸未来： 新机遇？_5iSl7R6DtaE"
        self.reject = [("OriginalAudio", 413), ("Translation", 429), ("Speech", 403)]
        self.extra = 'retry_upload_bytes=14000\nsingle_voice=true\nlocal_tts=true\nvolume="1.50"\n'
        self.poll(update(1))
        self.assertEqual(self.job()["status"], "Failed")
        audio = [m for m in self.media if m[0] == "OriginalAudio"]
        self.assertGreater(len(audio), 1)
        for (kind, _), name in zip(self.times, self.upload_names, strict=True):
            stem = translated if kind in ("Translation", "Speech") else "YouTube Episode_5iSl7R6DtaE"
            self.assertTrue(name.startswith(stem + "."), name)
        self.assertTrue(any(".part001-of-" in n for n in self.upload_names))
        self.assertIn("YouTube Episode_5iSl7R6DtaE.md", self.upload_names)
        self.assertRegex(self.upload_names[-2], r"\.zh\.r1-t1-[a-f0-9]{12}\.hymt\.md$")
        self.assertRegex(self.upload_names[-1], r"\.zh\.r1-t1-[a-f0-9]{12}\.audio-[a-f0-9]{12}\.hymt\.mp3$")
        for i, (_, caption, file, calls) in enumerate(audio):
            self.assertIn(f"({i+1}/{len(audio)})", caption)
            self.assertLessEqual(len(file), 14000)
            self.assertFalse(any(row[0] == "elevenlabs" for row in calls))
        self.assertEqual([m[0] for m in self.media[len(audio):]], ["Transcript", "Translation"])
        transcript, translation = self.media[-2:]
        self.assertTrue(translation[1].startswith("回望/未来: 新机遇? · 中文译文"))
        self.assertIn(b"END OF TRANSCRIPT", transcript[2])
        self.assertNotIn("hymt", [row[0] for row in transcript[3]])
        self.assertIn(b"Schema: translated-v2", translation[2])
        self.assertNotIn("md2audio", [row[0] for row in translation[3]])
        retries = [t for s,t in self.times if s=="Translation"]
        self.assertGreaterEqual(retries[1]-retries[0], 1)
        job_path, = (self.state / "jobs").glob("*.json")
        legacy = self.job()
        for sent in legacy["sent"]:
            if sent.pop("translation", None):
                sent["filename"] = legacy["filename"] + ".zh.md"
        job_path.write_text(json.dumps(legacy))
        media_before = len(self.media)
        before = self.calls()
        self.disable_subtitles = False  # Resuming a legacy translation does not add new files.
        self.poll(update(1), update(2, "/resume " + URL))
        self.disable_subtitles = True
        self.assertEqual(self.job()["status"], "Done")
        self.assertEqual([row[0] for row in self.media[media_before:]], ["Speech"])
        self.assertTrue(self.media[-1][1].startswith("回望/未来: 新机遇? · 中文配音"))
        self.assertTrue(self.upload_names[-1].startswith(translated + ".zh."))
        self.assertEqual(self.calls(), before)
        self.assertEqual(len(self.paid()), 1)
        self.assertIn("--local-tts", next(r for r in before if r[0] == "md2audio"))
        self.assertNotIn("ntn", [r[0] for r in before])
        n = len(self.media)
        self.poll(update(3, "/pod https://www.youtube.com/watch?v=5iSl7R6DtaE&t=40"))
        self.assertEqual(self.job()["status"], "Done")
        self.assertEqual(len(self.paid()), 1)
        resent = self.media[n:]
        self.assertEqual([m[0] for m in resent], ["OriginalAudio", "Transcript", "Translation", "Speech"])
        self.assertIsInstance(resent[0][2], bytes)
        self.assertIn("(1/1)", resent[0][1])
        self.assertEqual([type(m[2]) for m in resent[1:]], [str, bytes, str])
        self.assertTrue(self.upload_names[-1].startswith(translated + ".zh."))
        self.assertEqual(self.job()["smaller"], [])
        self.assertEqual(len(list((self.state/"jobs").glob("*.json"))), 1)

    def assert_retry_card(self, start, request_id, topic=None):
        calls = self.wire[start:]
        (queued,) = [f for m, f in calls if m == "sendMessage" and f["text"] == "Queued."]
        self.assertEqual(queued["reply_parameters"]["message_id"], request_id)
        self.assertEqual(queued.get("message_thread_id"), topic)
        self.assertEqual({f["message_id"] for m, f in calls if m == "editMessageText"},
                         {self.job()["progress_id"]})

    def test_repeated_download_failure_replies_to_the_latest_message(self):
        self.groups()
        (self.bin/"yt-dlp").unlink()
        self.poll(group(1))
        old = self.job()["progress_id"]
        for n, text in [(2, URL), (3, "/resume@FixtureBot " + URL)]:
            before = len(self.wire)
            request = group(n, text)
            self.poll(request)
            self.assert_retry_card(before, 1000 + n)
            current = self.job()["progress_id"]
            self.assertNotEqual(current, old)
            self.assertTrue(self.text_messages[GROUP, current]["text"].startswith("Failed at download"))
            old = current
            self.poll(request)
            self.assertEqual(self.job()["progress_id"], current)
        self.assertEqual(len(self.text_messages), 3)
        self.assertEqual(len(self.paid()), 0)

    def test_repeated_links_resume_once_and_keep_confirmed_deliveries(self):
        self.groups()
        canonical = "https://www.youtube.com/watch?v=5iSl7R6DtaE&t=40"
        (self.root/"lose-audio").touch()
        self.poll(group(1, topic=73), group(2, canonical, topic=73))
        self.assertEqual(self.job()["status"], "Failed")
        self.assertEqual(self.job()["update"], 1)
        self.assertEqual([r[0] for r in self.media], ["OriginalAudio", "Transcript", "Translation"])
        self.assertTrue(any("in progress" in s for s in self.messages))
        before = len(self.wire)
        self.poll(group(3, canonical, topic=73))
        self.assert_retry_card(before, 1003, 73)
        self.assertEqual(self.job()["status"], "Done")
        self.assertEqual([r[0] for r in self.media], ["OriginalAudio", "Transcript", "Translation", "Speech"])
        completed = self.job()
        calls = self.calls()
        self.poll(group(4, topic=73))
        self.assertEqual(self.job(), completed)
        self.assertEqual(self.calls(), calls)
        self.assertEqual(len(self.media), 4)
        self.poll(group(5, f"{URL}\n\n{OTHER}", topic=73))
        self.assertEqual(len(self.media), 8)
        self.assertEqual(len(self.paid()), 2)
        self.assertIn(completed, self.jobs())
        self.assertFalse(any("Already recorded" in s for s in self.messages))
        self.poll(group(6, "/resend " + URL, topic=73), group(7, topic=73))
        self.assertEqual(len(self.media), 12)
        self.assertEqual(len(self.paid()), 2)
        self.assertFalse(any("Current stage: done" in s for s in self.messages))

    def start_new_cli_revision(self):
        ep, = (self.data/"episodes").iterdir()
        # A separate CLI retranscription prepared r2 but has not submitted it.
        (ep/"r2").mkdir()
        shutil.copyfile(ep/"r1/plan.json", ep/"r2/plan.json")
        (ep/"revision.json").write_text("2")
        return ep

    def test_repeat_recovers_lock_contention_before_pinning_cached_revision(self):
        self.write_config()
        self.call("ingest", URL, "--no-notion", "-o", str(self.root/"export"))
        ep = self.start_new_cli_revision()
        shutil.copytree(ep/"r1", ep/"r2", dirs_exist_ok=True)
        with (ep/".lock").open("a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            self.poll(update(1))
            self.assertEqual(self.job()["status"], "Failed")
            self.assertEqual(self.job()["grant_revision"], "")
            self.assertFalse(self.media)
        self.poll(update(2))
        self.assertEqual(self.job()["status"], "Done")
        self.assertEqual(self.job()["grant_revision"], ep.name + "/r2")
        self.assertEqual(len(self.paid()), 1)

    def test_repeat_pins_cached_revision_before_first_audio_delivery(self):
        self.write_config()
        self.call("ingest", URL, "--no-notion", "-o", str(self.root/"export"))
        probe = self.bin/"ffprobe"
        backup = probe.rename(self.bin/"saved-probe")
        self.poll(update(1))
        backup.rename(probe)
        self.assertEqual(self.job()["status"], "Failed")
        self.assertFalse(self.media)
        ep = self.start_new_cli_revision()
        job = self.job()
        self.assertEqual(job["grant_revision"], ep.name + "/r1")
        # A job written by older pollers had no grant yet at this checkpoint.
        job["grant_revision"] = ""
        path, = (self.state/"jobs").glob("*.json")
        path.write_text(json.dumps(job))
        self.poll(update(2))
        self.assertEqual(len(self.paid()), 1)
        self.assertFalse(self.media)

    def test_repeat_after_tts_failure_cannot_switch_asr_revision(self):
        (self.root/"lose-audio").touch()
        self.poll(update(1))
        self.assertEqual(self.job()["stage"], "TTS")
        delivered = list(self.media)
        ep = self.start_new_cli_revision()
        self.poll(update(2))
        self.assertEqual(len(self.paid()), 1)
        self.assertEqual(self.media, delivered)
        self.assertEqual((ep/"revision.json").read_text().strip(), "2")
        # Even a complete r2 has different delivery keys.
        shutil.copytree(ep/"r1", ep/"r2", dirs_exist_ok=True)
        self.poll(update(3))
        self.assertEqual(self.media, delivered)
        (ep/"revision.json").write_text("1")
        self.poll(update(4))
        self.assertEqual(self.job()["status"], "Done")
        self.assertEqual([m[0] for m in self.media[len(delivered):]], ["Speech"])
        self.assertEqual(len(self.paid()), 1)

    def test_repeat_cannot_bill_a_new_revision_before_transcript_delivery(self):
        (self.root/"lose-audio").touch()
        self.poll(update(1))
        job = self.job()
        ep = self.start_new_cli_revision()
        path, = (self.state/"jobs").glob("*.json")
        # A cached legacy job may have only the audio receipt and no billing grant.
        job["sent"] = job["sent"][:1]
        job["stage"] = "Transcript upload"
        job["grant_revision"] = ""
        path.write_text(json.dumps(job))
        self.poll(update(2))
        self.assertEqual(len(self.paid()), 1)
        self.assertEqual(self.job()["sent"], job["sent"])
        job["sent"] = []
        job["grant_revision"] = ep.name + "/r1"
        job["stage"] = "OriginalAudio upload"
        path.write_text(json.dumps(job))
        self.poll(update(3))
        self.assertEqual(len(self.paid()), 1)
        self.assertEqual(self.job()["sent"], [])

    def test_stage_failures_unknown_asr_and_retention(self):
        self.extra = "max_queued=1\n"
        (self.root/"lose-asr").touch()
        self.poll(update(1))
        self.assertEqual(self.job()["stage"], "ASR")
        reservation = self.ledger()
        self.assertEqual(sum(map(len, reservation.values())), 1)
        # Older pollers had no grant when a prior CLI submission was unresolved.
        path, = (self.state/"jobs").glob("*.json")
        path.write_text(json.dumps(dict(self.job(), grant_revision="", stage="OriginalAudio upload")))
        self.poll(update(2))
        self.assertEqual(self.job()["update"], 2)
        self.assertEqual(self.job()["status"], "Failed")
        self.assertFalse(self.job().get("cached_asr_only", False))
        self.assertEqual(len(self.paid()), 1)
        self.assertEqual(self.ledger(), reservation)
        ep = next((self.data/"episodes").iterdir())
        self.call("resume", ep.name, "--recover-id", "fixture", "--no-notion")
        (ep/json.loads((ep/"audio.json").read_text())["file"]).unlink()
        (self.root/"lose-translation").touch()
        self.poll(update(3, "/resume " + URL))
        self.assertEqual(self.job()["stage"], "translation")
        self.assertTrue((ep/json.loads((ep/"audio.json").read_text())["file"]).is_file())
        (self.root/"lose-audio").touch()
        self.poll(update(4, "/resume " + URL))
        self.assertEqual(self.job()["stage"], "TTS")
        self.poll(update(5, "/resume " + URL))
        self.assertEqual(self.job()["status"], "Done")
        self.assertEqual([r[0] for r in self.media], ["OriginalAudio","Transcript","Translation","Speech"])
        self.assertEqual(len(self.paid()), 1)

    def test_killed_after_remote_accept_and_optional_publication(self):
        self.top = "retain_audio=false\n"
        self.extra = f'notion_parent="page:{"1"*32}"\nmax_queued=1\nmax_jobs=1\n'
        (self.root/"pages").write_text(json.dumps({"1"*32: {"id":"1"*32}}))
        progress_edited = threading.Event()

        def wait_for_progress(method, fields):
            if method == "editMessageText" and " · Elapsed " in fields["text"]:
                progress_edited.set()
            if method == "sendDocument" and b" Transcript " in fields.get("caption", b""):
                self.assertTrue(progress_edited.wait(35))
                deadline = time.monotonic() + 7
                while list((self.state/"jobs").glob("*.progress-edit")):
                    self.assertLess(time.monotonic(), deadline, "progress edit did not settle")
                    time.sleep(0.02)
            return 200

        self.delivery_status = wait_for_progress
        self.interrupt = "Transcript"
        self.poll(update(1), expected=-signal.SIGKILL)
        self.assertEqual(self.job()["status"], "Pending")
        progress_id = self.job()["progress_id"]
        self.assertIn(" · Elapsed ", self.text_messages[ME, progress_id]["text"])
        self.assertEqual([m[0] for m in self.media], ["OriginalAudio", "Transcript"])
        self.assertEqual(len(self.paid()), 1)
        self.delivery_status = lambda method, fields: 200
        # A failed optional publisher cannot prevent all four artifacts reaching the user.
        (self.bin/"ntn").unlink()
        self.poll(update(1))
        self.assertEqual([m[0] for m in self.media],
                         ["OriginalAudio", "Transcript", "Transcript", "Translation", "Speech"])
        self.assertEqual(self.job()["stage"], "publication")
        self.assertEqual(self.job()["status"], "Failed")
        (self.bin/"ntn").symlink_to(Path(__file__).with_name("fake_cli.py").resolve())
        source = next((self.data/"episodes").glob("*/download/*.m4a"))
        attempts = []
        allow_terminal_send = False
        def publication(method, fields):
            if method == "editMessageText" and "https://notion.so/" in fields["text"]:
                self.assertTrue(source.is_file())
                job = self.job()
                self.assertEqual(job["status"], "Done")
                self.assertEqual(job["notice"], fields["text"])
                attempts.append(fields["text"])
                if not allow_terminal_send:
                    return 503
            return 200
        self.delivery_status = publication
        result = self.poll(update(2, "/resume " + URL))
        self.assertEqual(self.job()["status"], "Done", result.stderr)
        self.assertTrue(attempts)
        self.assertTrue(source.is_file())
        allow_terminal_send = True
        self.poll()
        self.assertFalse(source.exists())
        self.assertIsNone(self.job().get("notice"))
        failed, status = self.status_messages()
        self.assertEqual(failed["message_id"], progress_id)
        self.assertNotEqual(status["message_id"], progress_id)
        self.assertEqual(set(attempts), {status["text"]})
        self.assertEqual(status["message_id"], self.job()["progress_id"])
        self.assertRegex(status["text"], r"^Completed\.\nhttps://notion\.so/\S+$")
        self.assertEqual(len(self.media), 5)
        self.poll(update(3, "https://youtu.be/dQw4w9WgXcQ"))
        self.assertIn("history is full", self.messages[-1])
        self.assertEqual(len(self.paid()), 1)

    def test_generic_source_requires_restricted_downloader(self):
        url = "https://example.org/p"
        self.poll(update(1, url))
        self.assertEqual(self.calls(), [])
        wrapper = self.root / "restricted"
        self.extra = f'restricted_downloader="{wrapper}"\n'
        self.assertIn("absolute executable", self.poll(update(2, url), expected=1).stderr)
        self.assertEqual(self.calls(), [])
        trusted = self.root/"restricted-tools"
        trusted.mkdir()
        real = trusted/"yt-dlp"
        real.symlink_to((self.bin/"yt-dlp").resolve())
        wrapper.write_text(f"""#!{sys.executable}
import json, os, sys
from pathlib import Path
assert 'POD2NOTION_TELEGRAM_TOKEN' not in os.environ
with Path({str(self.root/'wrapped')!r}).open('a') as f:
    print(json.dumps(sys.argv[1:]), file=f)
if Path({str(self.root/'deny-network')!r}).exists():
    sys.exit(1)
os.execv({str(real)!r}, [{str(real)!r}, *sys.argv[1:]])
""")
        wrapper.chmod(0o700)
        (self.root/"deny-network").touch()
        self.poll(update(2, url))
        self.assertEqual(self.job()["status"], "Failed")
        self.assertEqual(self.calls(), [])
        (self.root/"deny-network").unlink()
        self.poll(update(3, "/resume " + url))
        self.assertEqual(self.job()["status"], "Done")
        args = list(map(json.loads, (self.root/"wrapped").read_text().splitlines()))
        self.assertEqual([("--dump-single-json" in a, a[-1]) for a in args],
                         [(True,url),(True,url),(False,url)])
        self.assertEqual(len(self.paid()), 1)
        # A changed external network policy applies to recovery of a deleted original too.
        (next((self.data/"episodes").glob("*/download/*.m4a"))).unlink()
        (self.root/"deny-network").touch()
        self.poll(update(4, "/resend " + url))
        self.assertEqual(self.job()["status"], "Failed")
        self.assertEqual(len(self.paid()), 1)

    def test_admission_and_path_validation(self):
        self.poll(update(1,user=99), update(2, chat=99), update(3, kind="group"),
                  update(4,"file:///episode"), update(5,"http://127.0.0.1/episode"),
                  update(6,"https://u@youtube.com/watch?v=5iSl7R6DtaE"),
                  update(7,URL+"/../local"))
        self.assertEqual(self.calls(), [])
        self.assertEqual(list((self.state/"jobs").glob("*.json")), [])
        self.extra = "max_data_bytes=1\n"
        self.poll(update(8))
        self.assertEqual(self.calls(), [])
        self.extra = "max_queued=2\nmax_jobs=2\n"
        self.poll(update(9))
        ep = next((self.data/"episodes").iterdir())
        receipt = ep/"audio.json"
        audio = json.loads(receipt.read_text())
        audio["file"] = "../private"
        receipt.write_text(json.dumps(audio))
        sent = len(self.media)
        self.poll(update(10, "/resend " + URL))
        self.assertEqual(self.job()["status"], "Failed")
        self.assertEqual(len(self.media), sent)
        self.assertEqual(len(self.paid()), 1)


    def groups(self, settings=""):
        self.extra = f"owner_user_id={OWNER}\nallow_owner_groups=true\n" + settings
        self.chats.update((OWNER, GROUP))

    def jobs(self):
        return [json.loads(p.read_text()) for p in (self.state/"jobs").glob("*.json")]

    def ledger(self):
        path = self.state/"ledger.json"
        return json.loads(path.read_text()) if path.exists() else {}

    def downloads(self):
        return [r for r in self.calls() if r[0] == "yt-dlp" and "--dump-single-json" not in r]

    def mcp(self, action, items=None):
        self.write_config()
        env = self.env.copy()
        del env["POD2NOTION_TELEGRAM_TOKEN"]
        before = len(self.requests)
        p = subprocess.run([APP, "--config", self.config, "--data-dir", self.data,
                            "telegram", "mcp", action], cwd=self.root, env=env,
                           input=json.dumps(items) if items is not None else "",
                           capture_output=True, text=True, timeout=30)
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(len(self.requests), before)
        return json.loads(p.stdout)

    def test_mcp_batch_uses_worker_and_separate_duration_credits(self):
        self.groups(f"[telegram.mcp]\nbot_id=42\nchat_id={GROUP}\ndaily_seconds=5\n")
        self.assertIn("error", self.mcp("submit", [THIRD, "https://example.org/episode"]))
        canonical = "https://www.youtube.com/watch?v=5iSl7R6DtaE"
        batch = self.mcp("submit", [URL, OTHER, canonical + "&t=40"])["jobs"]
        ids = [j["job_id"] for j in batch]
        self.assertEqual(ids[0], ids[2])
        self.assertNotEqual(ids[0], ids[1])
        self.assertEqual([j["status"] for j in batch], ["queued"] * 3)
        self.assertEqual(self.calls(), [])
        self.assertEqual(self.jobs(), [])

        # Metadata underestimates the four-second source. Only the first episode fits.
        (self.root/"metadata-duration").write_text("1")
        self.poll()
        self.poll()
        records = self.mcp("status", ids)["jobs"]
        self.assertEqual([j["job_id"] for j in records], ids)
        self.assertEqual([j["status"] for j in records], ["done", "waiting_for_credit", "done"])
        self.assertEqual(self.downloads()[0][-1], canonical)
        self.assertEqual(len(self.paid()), 1)
        stages = ["OriginalAudio", "Transcript", "Translation", "Speech"]
        self.assertEqual([m[0] for m in self.media], stages)
        self.assertEqual([f["offset"] for m, f in self.wire if m == "getUpdates"], [0, 0])
        self.assertFalse((self.state/"offset").exists())
        for method, fields in self.wire:
            if method in ("sendAudio", "sendDocument", "sendMessage"):
                self.assertEqual(int(fields["chat_id"]), GROUP)
                self.assertNotIn("reply_parameters", fields)
                self.assertNotIn("reply_to_message_id", fields)
        credits = self.mcp("credits")
        self.assertEqual((credits["limit_seconds"], credits["used_seconds"],
                          credits["remaining_seconds"]), (5, 4, 1))

        self.poll(group(1, THIRD, topic=73))
        self.assertEqual(json.loads((self.state/"offset").read_text())["offset"], 2)
        self.assertEqual(len(self.paid()), 2)
        self.assertEqual(self.mcp("credits"), credits)
        ledger = self.ledger()
        self.assertTrue(ledger)
        reset = self.mcp("reset")
        self.assertEqual((reset["used_seconds"], reset["remaining_seconds"]), (0, 5))
        self.assertEqual(self.ledger(), ledger)
        self.poll()
        self.assertEqual(self.mcp("status", [ids[1]])["jobs"][0]["status"], "done")
        self.assertEqual(self.mcp("credits"), credits)

        # A Telegram delivery in another topic must not be rerouted to the MCP destination.
        replay = self.mcp("submit", [canonical, OTHER, THIRD])["jobs"]
        self.assertEqual([j["job_id"] for j in replay[:2]], ids[:2])
        self.poll()
        self.assertEqual(self.mcp("status", [replay[2]["job_id"]])["jobs"][0]["status"], "already_recorded")
        self.assertEqual(next(j["topic"] for j in self.jobs() if j["update"] == 1), 73)
        self.assertEqual(len(self.paid()), 3)
        self.assertEqual([m[0] for m in self.media], stages * 3)

    def test_mcp_recover_after_credit_write_and_before_job_save(self):
        self.groups(f'[telegram.mcp]\nbot_id=42\nchat_id={GROUP}\ndaily_seconds=4\n'
                    f'restricted_downloader="{self.bin/"yt-dlp"}"\n')
        url = "https://example.org/p"
        key = self.mcp("submit", [url])["jobs"][0]["job_id"]
        # Simulate a durable reservation but a ticket still at zero on disk.
        today = self.mcp("credits")["day"]
        (self.state/"mcp-credits.json").write_text(json.dumps({"day": today, "charges": {key: 4}}))
        self.reject = [("Translation", 403)]
        self.poll()
        self.assertEqual(self.job()["status"], "Failed")
        self.assertEqual(len(self.paid()), 1)
        self.poll(group(1, "/resume " + url, user=OWNER))
        self.assertEqual(self.job()["status"], "Done")
        self.poll(group(2, "/resend " + url, user=OWNER))
        self.assertEqual(self.job()["update"], 2)
        self.assertEqual(len(self.paid()), 1)
        self.assertEqual(self.mcp("credits")["used_seconds"], 4)
        self.poll(group(3, "/pod https://example.org/other", user=OWNER))
        self.assertEqual(len(self.jobs()), 1)

    def test_mcp_exact_exhaustion_rollover_and_oversized_episode(self):
        self.groups(f"[telegram.mcp]\nbot_id=42\nchat_id={GROUP}\ndaily_seconds=4\n")
        ids = [j["job_id"] for j in self.mcp("submit", [URL, OTHER])["jobs"]]
        self.poll()
        self.poll()
        self.assertEqual(self.mcp("credits")["remaining_seconds"], 0)
        self.assertEqual([j["status"] for j in self.mcp("status", ids)["jobs"]],
                         ["done", "waiting_for_credit"])
        self.assertEqual(len(self.downloads()), 1)
        self.assertEqual(len(self.paid()), 1)

        path = self.state/"mcp-credits.json"
        saved = json.loads(path.read_text())
        saved["day"] = "2024-01-01"
        path.write_text(json.dumps(saved))
        self.poll()
        self.assertEqual(self.mcp("status", ids)["jobs"][1]["status"], "done")
        self.assertEqual(self.mcp("credits")["used_seconds"], 4)
        self.assertEqual(len(self.paid()), 2)

        self.groups(f"[telegram.mcp]\nbot_id=42\nchat_id={GROUP}\ndaily_seconds=3\n")
        self.mcp("reset")
        before = len(self.media)
        too_long = self.mcp("submit", [THIRD])["jobs"][0]["job_id"]
        self.poll()
        self.assertEqual(self.mcp("status", [too_long])["jobs"][0]["status"], "failed")
        self.assertEqual(self.mcp("credits")["used_seconds"], 0)
        self.assertEqual(len(self.media), before)
        self.assertEqual(len(self.paid()), 2)

    def test_group_admission_threading_and_publication_privacy(self):
        self.extra = f'owner_user_id={OWNER}\nnotion_parent="page:{"1"*32}"\n'
        self.chats.update((OWNER, GROUP))
        denied = {GROUP-1: "administrator", GROUP-2: "member", GROUP-3: 400, GROUP-4: 403}
        self.member = lambda chat: denied.get(chat, "creator")
        self.poll(*(group(i, chat=c) for i, c in enumerate(denied, 1)),
                  group(5, kind="channel"), group(6, f"/pod@AnotherBot {URL}"))
        self.assertEqual(self.jobs(), [])
        self.assertEqual(self.messages, [])
        self.assertEqual(self.calls(), [])
        self.assertEqual([f["chat_id"] for m,f in self.wire if m=="getChatMember"], list(denied))
        self.poll(group(7, f"/pod@fixturebot\n  {URL}", kind="group"))
        self.assertEqual(self.job()["status"], "Done")
        self.assertEqual(len(self.paid()), 1)
        self.assertFalse(any(r[0] == "ntn" for r in self.calls()))
        delivered = [(m,f) for m,f in self.wire if m in ("sendAudio","sendDocument","sendMessage")]
        self.assertTrue(delivered)
        for _, fields in delivered:
            self.assertEqual(int(fields["chat_id"]), GROUP)
            reply = fields.get("reply_parameters")
            if isinstance(reply, bytes):
                reply = json.loads(reply)
            self.assertEqual(reply["message_id"] if reply else int(fields["reply_to_message_id"]), 1007)
        self.assertFalse(any("notion.so" in text for text in self.messages))
        before = len(self.media)
        wire_start = len(self.wire)
        self.poll(group(8, "/resend " + URL))
        self.assertEqual(len(self.media), before * 2)
        self.assertTrue(all(isinstance(row[2], str) for row in self.media[before:]))
        self.assertNotIn("sendChatAction", [m for m, _ in self.wire[wire_start:]])
        self.assertEqual(len(self.paid()), 1)

    def test_help_shows_default_edge_in_the_original_topic(self):
        self.groups()
        self.poll(group(1, "/help", topic=73), update(2, "/help", user=42, chat=42))
        replies = [fields for method, fields in self.wire if method == "sendMessage"]
        self.assertEqual(len(replies), 1)
        self.assertEqual(replies[0]["chat_id"], GROUP)
        self.assertEqual(replies[0]["message_thread_id"], 73)
        self.assertIn("Free Microsoft Edge preset voices are the default.", replies[0]["text"])
        self.assertIn("/dub", replies[0]["text"])
        self.assertEqual(self.jobs(), [])
        self.assertEqual(self.calls(), [])

    def test_status_edits_and_native_upload_action_in_forum_topic(self):
        self.groups()
        topic = 73
        title = "An episode title that is longer than the maximum filename title prefix. This is its ending."
        (self.root/"metadata-fixture.json").write_text(json.dumps({"title": title}))
        actions = []
        refreshes = []
        slow_start = []
        refreshed_twice = threading.Event()

        def observe(method, fields):
            now = time.monotonic()
            if method == "sendChatAction":
                self.assertEqual((fields["chat_id"], fields["message_thread_id"]), (GROUP, topic))
                actions.append(now)
                if slow_start and not refreshed_twice.is_set():
                    refreshes.append(now)
                    if len(refreshes) == 2:
                        refreshed_twice.set()
            elif method in ("sendAudio", "sendDocument") and not slow_start:
                self.assertIsInstance(fields.get("audio", fields.get("document")), bytes)
                self.assertTrue(actions, "first native action must precede the multipart request")
                slow_start.append(now)
                self.assertTrue(refreshed_twice.wait(12), "missing refresh during blocked multipart")
            return 200

        def polling(offset):
            if offset <= 1:
                return 200, [group(1, topic=topic)]
            self.assertEqual(self.job()["status"], "Done")
            before = len(actions)
            time.sleep(5.5)  # Keep the poller alive long enough for a leaked timer to fire.
            self.assertEqual(len(actions), before)
            return 503, []

        self.delivery_status = observe
        self.poll_response = polling
        self.poll(continuous=True, expected=1)
        first = next(t for t in reversed(actions) if t <= slow_start[0])
        for interval in (refreshes[0] - first, refreshes[1] - refreshes[0]):
            self.assertGreaterEqual(interval, 3)
            self.assertLess(interval, 5.5)
        (status,) = self.status_messages()
        self.assertEqual(status["chat"]["id"], GROUP)
        posts = [(i, f) for i, (m, f) in enumerate(self.wire) if m == "sendMessage"]
        edits = [(i, f) for i, (m, f) in enumerate(self.wire) if m == "editMessageText"]
        media = [i for i, (m, _) in enumerate(self.wire) if m in ("sendAudio", "sendDocument")]
        self.assertTrue(any(media[0] < i < media[-1] and "OriginalAudio" in f["text"] for i, f in edits))
        self.assertTrue(all(f["message_thread_id"] == topic for _, f in posts))
        self.assertTrue(all(f["reply_parameters"]["message_id"] == 1001 for _, f in posts))
        self.assertEqual([f["text"] for _, f in posts if not f["text"].startswith((
            "Episode title (", "Episode description (", "Translated episode title (", "Translated episode description ("
        ))], ["Queued."])
        self.assertGreater(edits[-1][0], media[-1])
        self.assertEqual(status["text"], "Completed.")
        self.assertEqual(status["message_id"], self.job()["progress_id"])
        self.assertEqual({(f["chat_id"], f["message_id"]) for _, f in edits}, {(GROUP, 20001)})
        self.assertNotIn("deleteMessage", self.requests)
        for kind, caption, _, _ in self.media:
            expected_title = f"zh {title}" if kind in ("Translation", "Speech") else title
            self.assertTrue(caption.startswith(expected_title + " · "), (kind, caption))
        self.assertTrue(all("This is its ending" not in name for name in self.upload_names))
        self.assertEqual(len(self.paid()), 1)

    def test_progress_edit_errors_do_not_interrupt_delivery(self):
        denied = []
        def refuse_progress(method, fields):
            if method == "sendAudio" and not self.media:
                time.sleep(4)
            if method == "editMessageText" and " · Elapsed " in fields["text"]:
                self.assertFalse(any(m == "deleteMessage" for m, _ in self.wire))
                denied.append(fields["text"])
                return 403
            return 200
        self.delivery_status = refuse_progress
        self.poll(update(1))
        self.assertEqual(self.job()["status"], "Done")
        self.assertEqual([row[0] for row in self.media], ["OriginalAudio", "Transcript", "Translation", "Speech"])
        (status,) = self.status_messages()
        self.assertTrue(denied)
        self.assertEqual(status["text"], "Completed.")
        self.assertEqual(len(self.paid()), 1)

    def test_deleted_progress_card_is_replaced_once_at_completion(self):
        self.groups()
        topic = 73
        tick = threading.Event()
        removed = []

        def delete_during_upload(method, fields):
            if method == "sendAudio" and not removed:
                ident = self.job()["progress_id"]
                self.text_messages.pop((GROUP, ident))
                removed.append((ident, len(self.wire)))
                self.assertTrue(tick.wait(30))
            if removed and method == "editMessageText" and " · Elapsed " in fields["text"]:
                tick.set()
            return 200

        self.delivery_status = delete_during_upload
        self.poll(group(1, topic=topic))
        self.assertEqual(self.job()["status"], "Done")
        (status,) = self.status_messages()
        self.assertEqual(status["text"], "Completed.")
        self.assertEqual(status["message_thread_id"], topic)
        ((ident, start),) = removed
        self.assertNotEqual(status["message_id"], ident)
        self.assertEqual(self.job()["progress_id"], status["message_id"])
        self.assertEqual([f["message_id"] for m, f in self.wire[start:] if m == "editMessageText"], [ident, ident])
        self.assertFalse(any(m == "sendMessage" and " · Elapsed " in f["text"] for m, f in self.wire))

    def test_late_progress_edit_cannot_overwrite_completion(self):
        self.late_progress_edit(kill_worker=False)

    def test_late_progress_edit_cannot_overwrite_completion_after_restart(self):
        self.late_progress_edit(kill_worker=True)

    def late_progress_edit(self, *, kill_worker):
        self.groups()
        topic = 73
        started = threading.Event()
        release = threading.Event()
        settled = threading.Event()
        late_results = []

        def delay_progress(method, fields):
            if method == "sendAudio" and not self.media:
                self.assertTrue(started.wait(12))
            if method == "editMessageText" and " · Elapsed " in fields["text"]:
                started.set()
                self.assertTrue(release.wait(30))
            return 200

        def close_late_response(fields, status):
            if " · Elapsed " not in fields["text"]:
                return False
            late_results.append((fields["message_id"], status))
            settled.set()
            return True  # The client already timed out while the server held the edit.

        self.delivery_status = delay_progress
        self.close_edit_response = close_late_response
        try:
            if kill_worker:
                self.interrupt = "OriginalAudio"
                self.poll(group(1, topic=topic), expected=-signal.SIGKILL)
                self.assertEqual(self.job()["status"], "Pending")
            self.poll(group(1, topic=topic))
        finally:
            release.set()
        self.assertTrue(settled.wait(5))
        self.assertEqual(late_results, [(20001, 400)])
        (status,) = self.status_messages()
        self.assertEqual(status["text"], "Completed.")
        self.assertEqual(status["message_thread_id"], topic)
        self.assertNotEqual(status["message_id"], 20001)
        self.assertEqual(self.job()["progress_id"], status["message_id"])
        self.assertEqual([f["message_id"] for m, f in self.wire if m == "deleteMessage"], [20001])
        self.assertFalse(any(m == "sendMessage" and " · Elapsed " in f["text"] for m, f in self.wire))

    def test_uneditable_progress_card_is_deleted_after_replacement(self):
        self.groups()
        topic = 73
        self.description = "Bad Request: message can't be edited"
        self.delivery_status = lambda m, f: 400 if m == "editMessageText" and f["text"] == "Completed." else 200
        self.poll(group(1, topic=topic))
        (status,) = self.status_messages()
        self.assertEqual(status["text"], "Completed.")
        self.assertEqual(status["message_thread_id"], topic)
        self.assertEqual(self.job()["progress_id"], status["message_id"])
        self.assertNotEqual(status["message_id"], 20001)
        self.assertEqual([(m, f.get("message_id")) for m, f in self.wire
                          if f.get("text") == "Completed." or m == "deleteMessage"],
                         [("editMessageText", 20001), ("sendMessage", None), ("deleteMessage", 20001)])

    def test_owner_groups_can_be_disabled_and_require_an_owner(self):
        self.extra = f"owner_user_id={OWNER}\nallow_owner_groups=false\n"
        self.poll(group(1))
        self.assertFalse(self.jobs())
        self.assertFalse(self.calls())
        self.assertFalse(self.messages)
        self.assertNotIn("getChatMember", self.requests)
        self.extra = ""
        self.poll(group(2))
        self.assertFalse(self.jobs())
        self.assertNotIn("getChatMember", self.requests)
        self.extra = "allow_owner_groups=true\n"
        failed = self.poll(group(2), expected=1)
        self.assertIn("owner_user_id", failed.stderr)
        self.assertFalse(self.jobs())

    def test_budget_edit_before_submission_requotes_measured_audio(self):
        self.groups("daily_budget_usd=10\nasr_usd_per_hour=3600\n")
        (self.root/"metadata-duration").write_text("2")
        def tighten(method, fields):
            if method == "sendAudio":
                self.config.write_text(self.config.read_text().replace("daily_budget_usd=10", "daily_budget_usd=0"))
            return 200
        self.delivery_status = tighten
        self.poll(group(1))
        self.assertEqual(self.job()["status"], "AwaitingOwnerApproval")
        self.assertEqual(len(self.paid()), 0)
        self.assertAlmostEqual(self.job()["quoted_usd"], 4, delta=.1)
        self.assertFalse(any(self.ledger().values()))

    def test_estimate_larger_than_approved_quote_pauses_again(self):
        self.groups("daily_budget_usd=0\nasr_usd_per_hour=3600\n")
        (self.root/"metadata-duration").write_text("2")
        self.poll(group(1))
        previous = self.job()["ticket"]
        self.poll(dm(2, "/approve " + previous))
        current = self.job()
        self.assertEqual(current["status"], "AwaitingOwnerApproval")
        self.assertNotEqual(current["ticket"], previous)
        self.assertAlmostEqual(current["quoted_usd"], 4, delta=.1)
        self.assertEqual(len(self.paid()), 0)
        self.poll(dm(3, "/approve " + current["ticket"]))
        self.assertEqual(self.job()["status"], "Done")
        self.assertEqual(len(self.paid()), 1)

    def test_group_revoked_before_bill(self):
        self.groups()
        checks = []
        def membership(chat):
            self.assertEqual(chat, GROUP)
            # Transfer ownership after the worker has delivered the original, before ASR.
            after_delivery = any(row[0] == "OriginalAudio" for row in self.media)
            checks.append(after_delivery)
            return "member" if after_delivery else "creator"
        self.member = membership
        self.poll(group(1))
        self.assertFalse(checks[0])
        self.assertTrue(checks[-1])
        self.assertEqual(self.job()["status"], "Failed")
        self.assertEqual(self.paid(), [])
        self.assertFalse(any(self.ledger().values()))

    def test_repeated_link_preserves_approval_and_cancellation(self):
        self.groups("daily_budget_usd=0\n")
        self.poll(group(1, topic=73))
        waiting = self.job()
        self.assertEqual(waiting["status"], "AwaitingOwnerApproval")
        self.poll(group(2, topic=73))
        self.assertIn("Waiting for owner approval", self.messages[-1])
        self.assertEqual(self.job(), waiting)
        self.member = lambda chat: "member"
        self.poll(dm(3, "/reject " + waiting["ticket"]))
        cancelled = self.job()
        self.assertEqual(cancelled["stage"], "cancelled")
        self.member = lambda chat: "creator"
        self.poll(group(4, topic=73))
        self.assertEqual(self.job(), cancelled)
        self.assertFalse(self.paid())

    def test_pending_quota_and_metadata_confirmation(self):
        self.groups()
        (self.root/"metadata-duration").write_text("10801")
        self.poll(group(1), group(2, OTHER), group(3, THIRD), group(4, THIRD, user=24))
        jobs = self.jobs()
        self.assertCountEqual([j["user"] for j in jobs], [23, 23, 24])
        self.assertTrue(all(j["status"] == "AwaitingConfirm" for j in jobs))
        self.assertEqual(self.downloads(), [])
        self.assertEqual(self.paid(), [])
        self.assertTrue(any("queue" in text.lower() for text in self.messages))
        ticket = next(j["ticket"] for j in jobs if j["update"] == 1)
        prompt = next(s for s in self.messages if f"/confirm {ticket}" in s)
        self.assertIn(f"/cancel {ticket}", prompt)
        self.assertIn("$", prompt)
        self.poll(group(5, f"/confirm {ticket}", user=24))
        self.assertEqual(self.downloads(), [])
        self.poll(group(6, f"/confirm {ticket}"))
        self.assertEqual(len(self.paid()), 1)
        self.assertEqual(next(j["status"] for j in self.jobs() if j["update"]==1), "Done")
        another = next(j for j in self.jobs() if j["update"] == 2)
        self.poll(group(7, "/cancel " + another["ticket"]))
        self.assertEqual(next(j["stage"] for j in self.jobs() if j["update"]==2), "cancelled")
        self.assertEqual(len(self.paid()), 1)

    def test_exact_duration_expiry_and_owner_self_request(self):
        self.groups("confirm_over_secs=2\ndaily_budget_usd=0\n")
        # Metadata predicts a short episode. The real fixture probes as four seconds.
        (self.root/"metadata-duration").write_text("1")
        self.poll(dm(1, URL))
        self.assertEqual(self.job()["status"], "AwaitingConfirm")
        self.assertTrue(self.downloads())
        self.assertFalse(self.paid())
        path = next((self.state/"jobs").glob("*.json"))
        job = self.job()
        self.assertGreater(job["expires"], time.time())
        old = job["ticket"]
        job["expires"] = int(time.time()) - 1
        path.write_text(json.dumps(job))
        self.poll(dm(2, "/confirm " + old))
        self.assertEqual(self.job()["stage"], "expired")
        self.assertFalse(self.paid())
        self.poll(dm(3, "/resume " + URL))
        ticket = self.job()["ticket"]
        self.assertTrue(ticket and ticket != old)
        self.poll(dm(4, "/confirm " + ticket))
        self.assertEqual(self.job()["status"], "Done")
        self.assertEqual(len(self.paid()), 1)
        self.assertTrue(any(self.ledger().values()))

    def test_cancel_and_resume_in_one_poll_retire_the_old_prompt(self):
        self.groups()
        (self.root/"metadata-duration").write_text("10801")
        self.poll(group(1))
        old = self.job()
        self.poll(group(2, "/cancel " + old["ticket"]), group(3, "/resume " + URL))
        current = self.job()
        self.assertEqual(self.text_messages[GROUP, old["progress_id"]]["text"], "Request cancelled.")
        self.assertNotEqual(old["ticket"], current["ticket"])
        self.assertIn("/confirm " + current["ticket"],
                      self.text_messages[GROUP, current["progress_id"]]["text"])
        self.assertEqual(self.paid(), [])

    def test_rate_limited_cancellation_retries_without_overwriting_new_progress(self):
        self.groups()
        (self.root/"metadata-duration").write_text("10801")
        self.poll(group(1))
        old = self.job()
        self.delivery_status = lambda _, f: 429 if f.get("text") == "Request cancelled." else 200
        self.poll(group(2, "/cancel " + old["ticket"]), group(3, "/resume " + URL))
        current = self.job()
        self.assertNotEqual(old["progress_id"], current["progress_id"])
        self.delivery_status = lambda *_: 200
        self.poll()
        self.assertEqual(self.text_messages[GROUP, old["progress_id"]]["text"], "Request cancelled.")
        self.assertIn("/confirm " + current["ticket"],
                      self.text_messages[GROUP, current["progress_id"]]["text"])
        self.assertEqual(self.paid(), [])

    def test_confirm_reply_requires_current_prompt_and_original_requester(self):
        self.groups()
        (self.root/"metadata-duration").write_text("10801")
        self.poll(group(1))
        (old,) = self.text_messages.values()
        self.assertIn("/confirm " + self.job()["ticket"], old["text"])
        self.poll(group(2, "/cancel " + self.job()["ticket"]))
        resumed = len(self.wire)
        self.poll(group(3, "/resume " + URL))
        prompt = self.text_messages[GROUP, self.job()["progress_id"]]
        current = self.job()["ticket"]
        self.assertIn("/confirm " + current, prompt["text"])
        self.assertNotIn(current, old["text"])
        self.assertNotEqual(old["message_id"], prompt["message_id"])
        self.assert_retry_card(resumed, 1003)
        self.poll(group(4, "/confirm"), group(5, "/confirm", reply=prompt, user=24),
                  group(6, "/confirm", reply=old),
                  group(7, "/confirm", topic=91, reply=prompt),
                  group(8, "/confirm", reply={**prompt, "chat": {"id": GROUP-1}}),
                  group(9, "/confirm", reply={**prompt, "from": {**prompt["from"], "id": 43}}),
                  group(10, "/confirm", reply={**prompt, "from": {**prompt["from"], "is_bot": False}}),
                  group(11, "/confirm", reply={**prompt, "text": "Previous request " + current}))
        self.assertEqual(self.job()["status"], "AwaitingConfirm")
        self.assertEqual(self.job()["ticket"], current)
        self.assertFalse(self.paid())
        self.assertFalse(self.downloads())
        self.poll(group(12, "/confirm", reply=prompt))
        self.assertEqual(self.job()["status"], "Done")
        self.assertEqual(len(self.paid()), 1)

    def test_confirm_reply_recovers_an_accepted_prompt_edit_with_a_lost_response(self):
        self.groups()
        topic = 73
        (self.root/"metadata-duration").write_text("10801")
        self.drop_response = "YouTube Episode —"
        self.poll(group(1, topic=topic))
        job = self.job()
        self.assertEqual(job["status"], "AwaitingConfirm")
        (prompt,) = [m for m in self.status_messages() if m["text"] == job["notice"]]
        self.assertEqual(prompt["message_id"], job["progress_id"])
        self.assertFalse(self.paid())
        self.poll()
        self.assertIsNone(self.job().get("notice"))
        self.assertEqual(list(self.status_messages()), [prompt])
        self.assertEqual([f["message_id"] for m, f in self.wire
                          if m == "editMessageText" and f["text"] == prompt["text"]], [prompt["message_id"]] * 2)

    def test_late_approval_edit_cannot_overwrite_completion(self):
        self.check_late_approval_edit(resume=False)

    def test_late_approval_edit_cannot_revive_a_cancelled_prompt_after_resume(self):
        self.check_late_approval_edit(resume=True)

    def check_late_approval_edit(self, resume):
        self.groups()
        topic = 73
        (self.root/"metadata-duration").write_text("10801")
        release = threading.Event()
        settled = threading.Event()
        delayed = []
        late_results = []

        def delay_first_prompt(method, fields):
            if method == "editMessageText" and "/confirm " in fields["text"] and not delayed:
                delayed.append(fields)
                self.assertTrue(release.wait(30))
            return 200

        def close_late_response(fields, status):
            if delayed and fields is delayed[0]:
                late_results.append(status)
                settled.set()
                return True
            return False

        self.delivery_status = delay_first_prompt
        self.close_edit_response = close_late_response
        try:
            self.poll(group(1, topic=topic))
            self.assertEqual(self.job()["status"], "AwaitingConfirm")
            self.assertTrue(delayed)
            self.poll()
            (prompt,) = self.status_messages()
            self.assertIn("/confirm " + self.job()["ticket"], prompt["text"])
            self.assertEqual(prompt["message_id"], delayed[0]["message_id"])
            if resume:
                self.poll(group(2, "/cancel", topic=topic, reply=prompt),
                          group(3, "/resume " + URL, topic=topic))
            else:
                self.poll(group(2, "/confirm", topic=topic, reply=prompt))
        finally:
            release.set()
        self.assertTrue(settled.wait(5))
        self.assertEqual(late_results, [400])
        (completed,) = self.status_messages()
        if resume:
            self.assertIn("/confirm " + self.job()["ticket"], completed["text"])
        else:
            self.assertEqual(completed["text"], "Completed.")
        self.assertNotEqual(completed["message_id"], prompt["message_id"])
        self.assertEqual(completed["message_id"], self.job()["progress_id"])
        self.assertEqual(len(self.paid()), 0 if resume else 1)

    def test_resend_finishes_previous_rate_limited_completion(self):
        self.groups('notion_parent="workspace"\ngroup_notion_publish=true\n')
        self.delivery_status = lambda m, f: 429 if m == "editMessageText" and f["text"].startswith("Completed.") else 200
        self.poll(group(1))
        previous = self.job()
        self.assertIn("https://notion.so/", previous["notice"])
        self.poll(group(2, "/resend " + URL))
        current = self.job()
        self.assertNotEqual(previous["progress_id"], current["progress_id"])
        self.groups()
        self.delivery_status = lambda *_: 200
        self.poll()
        for job in (previous, current):
            self.assertEqual(self.text_messages[GROUP, job["progress_id"]]["text"], "Completed.")
        self.assertEqual(len(self.paid()), 1)

    def test_legacy_confirm_reply_requires_authentic_prompt_and_matching_ticket(self):
        self.groups()
        (self.root/"metadata-duration").write_text("10801")
        self.poll(group(1))
        (prompt,) = self.text_messages.values()
        job = self.job()
        self.assertIn("/confirm " + job["ticket"], prompt["text"])
        # Drop the returned status ID to model the previous job format.
        (id_field,) = [key for key, value in job.items() if value == prompt["message_id"]]
        del job[id_field]
        next((self.state/"jobs").glob("*.json")).write_text(json.dumps(job))
        self.poll(group(2, "/confirm", reply={**prompt, "from": {"id": 23, "is_bot": False}}),
                  group(3, "/confirm", reply={**prompt, "text": "/confirm expired"}))
        self.assertEqual(self.job()["status"], "AwaitingConfirm")
        self.assertFalse(self.paid())
        self.poll(group(4, "/confirm", reply=prompt))
        self.assertEqual(self.job()["status"], "Done")
        self.assertEqual(len(self.paid()), 1)

    def test_owner_approval_identity_and_cache(self):
        self.groups("daily_budget_usd=0\n")
        (self.root/"metadata-duration").write_text("14400")
        self.poll(group(1))
        job = self.job()
        self.assertEqual(job["status"], "AwaitingOwnerApproval")
        ticket = job["ticket"]
        prompts = {chat: msg["text"] for (chat, _), msg in self.text_messages.items()}
        self.assertCountEqual([chat for chat, _ in self.text_messages], [GROUP, OWNER])
        self.assertIn("budget", prompts[GROUP].lower())
        for method, fields in self.wire:
            if method != "sendMessage":
                continue
            if fields["chat_id"] == GROUP:
                self.assertEqual(fields["reply_parameters"]["message_id"], 1001)
            else:
                self.assertNotIn("reply_parameters", fields)
        for value in ("/approve " + ticket, "/reject " + ticket, "YouTube Episode", "user23", "$"):
            self.assertIn(value, prompts[OWNER])
        self.assertNotIn("/confirm", prompts[GROUP])
        cmd = f"/approve {ticket}"
        anon = group(2, cmd, user=1087968824)
        anon["message"]["from"].update(is_bot=True, username="GroupAnonymousBot")
        anon["message"]["sender_chat"] = {"id": GROUP}
        counts = len(self.messages)
        self.poll(anon, group(3, cmd), update(4, cmd, user=23, chat=OWNER),
                  group(5, f"/confirm {ticket}"))
        self.assertTrue(any("private" in s.lower() or "dm" in s.lower() for s in self.messages[counts:]))
        self.assertEqual(self.job()["status"], "AwaitingOwnerApproval")
        self.assertEqual(self.downloads(), [])
        self.assertEqual(self.paid(), [])
        self.poll(dm(6, "/reject " + ticket))
        self.assertEqual(self.job()["stage"], "cancelled")
        self.assertFalse(any(self.ledger().values()))
        self.poll(group(7, "/resume " + URL))
        ticket = self.job()["ticket"]
        self.poll(dm(8, "/approve " + ticket))
        self.assertEqual(self.job()["status"], "Done")
        self.assertEqual(len(self.paid()), 1)
        ledger = self.ledger()
        self.assertEqual(sum(len(parts) for parts in ledger.values()), 1)
        # Same episode, new private requester: neither duration nor budget needs approval.
        self.poll(update(9))
        self.assertEqual([j["status"] for j in self.jobs()], ["Done", "Done"])
        self.assertEqual(len(self.paid()), 1)
        self.assertEqual(self.ledger(), ledger)

    def test_local_daily_budget_and_durable_ledger(self):
        self.groups("daily_budget_usd=6\nasr_usd_per_hour=3600\n")
        utc = datetime.now(timezone.utc)
        # Force a different date from UTC without changing the host clock.
        hours = 14 if utc.hour >= 10 else -12
        self.env["TZ"] = "LCL-14" if hours == 14 else "LCL+12"
        zone = timezone(timedelta(hours=hours))
        self.poll(dm(1, URL))
        ledger = self.ledger()
        self.assertEqual(len(ledger), 1)
        day, parts = next(iter(ledger.items()))
        self.assertIn(day, (utc.astimezone(zone).date().isoformat(), datetime.now(zone).date().isoformat()))
        self.assertEqual(len(parts), 1)
        self.assertAlmostEqual(next(iter(parts.values())), 4, delta=.1)
        self.poll(group(2, OTHER))
        job = next(j for j in self.jobs() if j["chat"] == GROUP)
        self.assertEqual(job["status"], "AwaitingOwnerApproval")
        self.assertEqual(len(self.paid()), 1)
        self.assertEqual(self.ledger(), ledger)
        yesterday = (datetime.fromisoformat(day) - timedelta(days=1)).date().isoformat()
        (self.state/"ledger.json").write_text(json.dumps({yesterday:parts}))
        self.poll(group(3, THIRD))
        self.assertEqual(len(self.paid()), 2)
        ledger = self.ledger()
        self.assertEqual(ledger[yesterday], parts)
        self.assertEqual(len(ledger[day]), 1)
        self.poll(group(4, "/resend " + THIRD))
        self.assertEqual(self.ledger(), ledger)
        self.assertEqual(len(self.paid()), 2)

    def test_definitive_asr_rejection_releases_reservation(self):
        self.groups("asr_usd_per_hour=3600\ndaily_budget_usd=5\n")
        tools = self.root/"reject-once"
        tools.mkdir()
        cli = tools/"elevenlabs"
        delegate = str(self.bin/"elevenlabs")
        cli.write_text(f"""#!{sys.executable}
import os, sys
from pathlib import Path
root = Path(os.environ["MOCK_ROOT"])
if "--dry-run" not in sys.argv and not (root/"rejection-ledger").exists():
    ledger = next((root/"data/telegram/bots").glob("*/ledger.json"))
    (root/"rejection-ledger").write_bytes(ledger.read_bytes())
    print("Error: HTTP 422 invalid request", file=sys.stderr)
    sys.exit(1)
os.execv({delegate!r}, [{delegate!r}, *sys.argv[1:]])
""")
        cli.chmod(0o700)
        self.env["PATH"] = str(tools) + os.pathsep + self.env["PATH"]
        self.poll(group(1))
        self.assertEqual(self.job()["status"], "Failed")
        reserved = json.loads((self.root/"rejection-ledger").read_text())
        self.assertEqual(sum(map(len, reserved.values())), 1)
        self.assertFalse(any(self.ledger().values()))
        self.poll(group(2))
        self.assertEqual(self.job()["status"], "Done")
        self.assertEqual(self.ledger(), reserved)
        self.assertEqual(len(self.paid()), 1)

    def test_hot_reload_xdg_keeps_last_valid_policy_in_same_process(self):
        xdg = self.root/"xdg"
        self.config = xdg/"pod2notion/config.toml"
        self.config.parent.mkdir(parents=True)
        self.env["XDG_CONFIG_HOME"] = str(xdg)
        self.explicit_config = False
        self.groups("max_queued=2\n")
        marker = "private-config-marker"
        phases = []

        def response(offset):
            phases.append((self.process.pid, self.wire[-1][1]["limit"]))
            phase = len(phases)
            if phase == 1:
                # Edit while getUpdates is blocked, before this batch is accepted.
                self.groups("max_queued=1\ndaily_budget_usd=0\n")
                self.top = 'data_dir="different-root"\n'
                self.write_config()
                text = self.config.read_text()
                if MODE == "cloud":
                    text = text.replace("mode='cloud'", "mode='local'\nendpoint='http://127.0.0.1:1'")
                else:
                    text = text.replace("mode='local'", "mode='cloud'").replace(f"endpoint='{self.origin}'", "")
                self.config.write_text(text)
                return 200, [group(1)]
            if phase == 2:
                self.assertEqual(self.job()["status"], "AwaitingOwnerApproval")
                self.config.write_text(f"[telegram]\ndaily_budget_usd='{marker}\n")
            elif phase == 3:
                self.groups("max_queued=2\ndaily_budget_usd=nan\n")
                self.write_config()
            elif phase == 4:
                self.config.unlink()
            elif phase == 5:
                # A complete valid edit recovers after parse, validation and read errors.
                self.groups("max_queued=3\n")
                self.write_config()
                return 200, [group(25, OTHER)]
            else:
                return 503, []
            # Retained group and owner policy remains observable during each invalid phase.
            return 200, [dm(phase + 20, "/budget")]

        self.poll_response = response
        result = self.poll(continuous=True, expected=1)
        self.assertEqual([n for _,n in phases], [2, 1, 1, 1, 1, 3])
        self.assertEqual(len({pid for pid,_ in phases}), 1)
        self.assertEqual(self.requests.count("getMe"), 1)
        self.assertEqual(len(self.paid()), 1)
        self.assertCountEqual([j["status"] for j in self.jobs()], ["AwaitingOwnerApproval", "Done"])
        budget = [f["text"] for m,f in self.wire if m=="sendMessage" and f["chat_id"]==OWNER and "/approve" not in f["text"]]
        self.assertEqual(len(budget), 3)
        self.assertTrue(all("$0.00" in text and "$3.00" not in text for text in budget))
        self.assertFalse((self.root/"different-root").exists())
        self.assertIn("restart", result.stderr.lower())
        self.assertIn("reload", result.stderr.lower())
        self.assertNotIn(marker, result.stderr)

    def test_later_part_413_resume_and_resend_with_new_budget(self):
        self.cap = 14000
        def reject_second(method, fields):
            if method == "sendAudio" and b"OriginalAudio (2/" in fields.get("caption", b""):
                return 413
            return 200
        self.delivery_status = reject_second
        self.poll(update(1))
        self.assertEqual(self.job()["status"], "Failed")
        self.assertEqual(len(self.media), 1)
        self.assertIn("OriginalAudio (1/", self.media[0][1])
        self.assertFalse(self.paid())
        self.delivery_status = lambda *_: 200
        self.poll(update(2, "/resume " + URL))
        self.assertEqual(self.job()["status"], "Done")
        originals = [m[1] for m in self.media if m[0]=="OriginalAudio"]
        self.assertGreater(len(originals), 1)
        self.assertEqual(len(set(originals)), len(originals))
        self.assertEqual(len(self.paid()), 1)
        # A later-part failure during a resend also needs a clean start at the new budget.
        def reject_second_again(method, fields):
            caption = fields.get("caption", "")
            if isinstance(caption, bytes):
                caption = caption.decode()
            return 413 if "OriginalAudio (2/" in caption else 200
        self.delivery_status = reject_second_again
        self.poll(update(3, "/resend " + URL))
        self.assertEqual(self.job()["status"], "Failed")
        self.cap = 12000
        self.delivery_status = lambda *_: 200
        before = len(self.media)
        self.poll(update(4, "/resend " + URL))
        self.assertEqual(self.job()["status"], "Done")
        resent = self.media[before:]
        self.assertIn("OriginalAudio (1/", resent[0][1])
        self.assertTrue(all(len(m[2]) <= self.cap for m in resent if isinstance(m[2], bytes)))
        self.assertEqual(len(self.paid()), 1)


    def test_split_delivery_preserves_complete_audio_before_upload_and_cleanup(self):
        self.cap = 14000
        self.top = "retain_audio=false\n"
        self.extra = "unsplit_cache_bytes=1000\n"
        self.env["XDG_CACHE_HOME"] = str(self.root / "custom-cache")
        cache = self.root / "custom-cache/pod2notion/telegram/unsplit"
        result = self.poll(update(1))
        self.assertIn("at most 1000 bytes fit", result.stderr)
        self.assertEqual(self.media, [])
        self.assertEqual(len(self.paid()), 0)
        source = next((self.data / "episodes").glob("*/download/*.m4a"))
        self.assertTrue(source.is_file())
        limit = source.stat().st_size + (self.root / "tts.mp3").stat().st_size
        self.extra = f"unsplit_cache_bytes={limit}\n"
        victim = cache / ("1" * 64) / "old.mp3"
        victim.parent.mkdir()
        victim.write_bytes(bytes(source.stat().st_size))

        def reject_second(method, fields):
            if method == "sendAudio" and b"OriginalAudio (2/" in fields.get("caption", b""):
                return 413
            return 200

        self.delivery_status = reject_second
        self.poll(update(2, "/resume " + URL))
        self.assertEqual(self.job()["status"], "Failed")
        self.assertFalse(victim.exists())
        cached_original, = cache.glob("*/*.m4a")
        expected = source.read_bytes()
        self.assertEqual(cached_original.read_bytes(), expected)
        self.assertNotEqual(cached_original.stat().st_ino, source.stat().st_ino)
        self.assertEqual(cached_original.stat().st_mode & 0o777, 0o600)
        self.assertIn("original", cached_original.name)
        cached_original.write_bytes(b"corrupt")
        (cache / ".unsplit-copy-test-interrupted").write_bytes(b"incomplete")

        self.delivery_status = lambda *_: 200
        self.poll(update(3, "/resume " + URL))
        self.assertEqual(self.job()["status"], "Done")
        self.assertEqual(cached_original.read_bytes(), expected)
        self.assertFalse(source.exists())
        self.assertFalse((cache / ".unsplit-copy-test-interrupted").exists())
        speech, = cache.glob("*/*.mp3")
        self.assertEqual(speech.read_bytes(), (self.root / "tts.mp3").read_bytes())
        self.assertEqual(len(self.paid()), 1)

    def test_single_audio_and_disabled_cache_do_not_materialize_full_copies(self):
        cache = self.root / ".cache/pod2notion/telegram/unsplit"
        self.poll(update(1))
        self.assertEqual(self.job()["status"], "Done")
        self.assertFalse(cache.exists())
        self.cap = 14000
        self.extra = "unsplit_cache_bytes=0\n"
        self.poll(update(2, "/resend " + URL))
        self.assertEqual(self.job()["status"], "Done")
        self.assertFalse(cache.exists())

    def test_expired_file_id_falls_back_only_on_bad_request(self):
        self.poll(update(1))
        def expired(method, fields):
            if isinstance(fields.get("document"), str):
                caption = fields["caption"]
                return 400 if " Transcript " in caption else 403
            return 200
        self.delivery_status = expired
        before = len(self.wire)
        self.poll(update(2, "/resend " + URL))
        self.assertEqual(self.job()["status"], "Failed")
        docs = [f["document"] for m,f in self.wire[before:] if m=="sendDocument"]
        self.assertEqual([type(d) for d in docs], [str, bytes, str])
        self.assertIn(b"END OF TRANSCRIPT", docs[1])
        self.assertEqual(len(self.paid()), 1)

    def test_oversize_document_gives_size_guidance_before_cached_id_fallback(self):
        self.poll(update(1))
        self.description = "Bad Request: file is too big"
        self.reject = [("Transcript", 400)]
        before = len(self.wire)
        self.poll(update(2, "/resend " + URL))
        self.assertEqual(self.job()["stage"], "Transcript upload")
        self.assertEqual(self.job()["status"], "Failed")
        docs = [f["document"] for m, f in self.wire[before:] if m == "sendDocument"]
        self.assertEqual(len(docs), 1)
        self.assertIsInstance(docs[0], str)
        guidance = self.messages[-1].lower()
        self.assertIn("increase", guidance)
        self.assertIn("/resume", guidance)
        self.assertEqual(len(self.paid()), 1)

    def test_failure_notice_is_retried_without_blocking_queue(self):
        (self.root/"lose-audio").touch()
        rejected = []
        def unavailable(method, fields):
            if method == "editMessageText" and "/resume" in fields["text"]:
                rejected.append(fields["text"])
                return 503
            return 200
        self.delivery_status = unavailable
        self.poll(update(1), update(2, OTHER))
        self.assertCountEqual([j["status"] for j in self.jobs()], ["Failed","Done"])
        failed = next(j for j in self.jobs() if j["status"]=="Failed")
        self.assertTrue(failed["notice"])
        self.assertNotIn(failed["notice"], self.messages)
        self.assertTrue(rejected)
        self.assertEqual(len(list(self.status_messages())), 2)
        self.assertEqual(len(self.paid()), 2)
        self.delivery_status = lambda *_: 200
        self.drop_response = failed["notice"]
        start = len(self.wire)
        self.poll()
        self.assertEqual(self.messages.count(failed["notice"]), 1)
        updated = next(j for j in self.jobs() if j["status"] == "Failed")
        self.assertEqual(set(rejected), {failed["notice"]})
        self.assertEqual(updated["progress_id"], failed["progress_id"])
        self.assertEqual(self.text_messages[ME, updated["progress_id"]]["text"], failed["notice"])
        before = list(self.messages)
        self.poll()
        self.assertEqual(self.messages, before)
        self.assertIsNone(next(j for j in self.jobs() if j["status"] == "Failed").get("notice"))
        self.assertEqual([(m, f.get("message_id")) for m, f in self.wire[start:]
                          if f.get("text") == failed["notice"]], [("editMessageText", failed["progress_id"])] * 2)
        self.assertEqual(len(list(self.status_messages())), 2)
        self.assertEqual(len(self.paid()), 2)

    def test_consecutive_429_returns_without_final_sleep(self):
        attempts = []
        def limited(offset):
            attempts.append(time.monotonic())
            return 429, []
        self.poll_response = limited
        self.retry_after = lambda _: 0 if len(attempts)==1 else 30
        self.poll(expected=1)
        self.assertEqual(len(attempts), 2)
        self.assertLess(time.monotonic() - attempts[-1], 5)
        self.assertFalse(self.paid())

    def test_stale_unconfirmed_resend_after_cursor_epoch_change(self):
        self.poll(update(10, message_id=100))
        resend = update(11, "/resend " + URL, message_id=101)
        def fail_ack(offset):
            if offset == 11:
                return 200, [resend]
            self.assertEqual(offset, 12)
            self.assertEqual(self.wire[-1][1]["limit"], 1)
            return 503, []
        self.poll_response = fail_ack
        self.poll(expected=1)
        cursor = self.state/"offset"
        saved = json.loads(cursor.read_text())
        saved["received_at"] -= 8*24*3600
        cursor.write_text(json.dumps(saved))
        self.poll_response = None
        self.poll(resend)
        self.assertEqual(len(self.media), 8)
        self.assertEqual(len(self.paid()), 1)
        self.assertFalse(any("Already recorded" in s for s in self.messages))

    def test_direct_episode_batch_deduplicates_and_keeps_source_order(self):
        self.groups(f'restricted_downloader="{self.bin/"yt-dlp"}"\n')
        acast = "https://shows.acast.com/fixture/episodes/one"
        canonical = "https://www.youtube.com/watch?v=5iSl7R6DtaE"
        event = dm(10, f"  {OTHER}\n \n{URL}\t{canonical}&t=40   {acast}\n")
        self.poll(event)
        jobs = sorted(self.jobs(), key=lambda j: j["batch_index"])
        expected = ["https://www.youtube.com/watch?v=dQw4w9WgXcQ", canonical, acast]
        self.assertEqual([j["url"] for j in jobs], expected)
        self.assertEqual([r[-1] for r in self.calls() if "--dump-single-json" in r], expected)
        self.assertEqual([(j["status"], j["message_id"], j["user"], j["chat"]) for j in jobs],
                         [("Done", 1010, OWNER, OWNER)] * 3)
        self.assertEqual(len(self.paid()), 3)
        before = self.media.copy()
        (self.state/"offset").unlink()
        self.poll(event)
        self.assertEqual(self.media, before)
        self.assertEqual(len(self.paid()), 3)

    def test_group_episode_batch_resumes_interrupted_admission_in_topic(self):
        self.groups()
        event = group(1, f"/pod@{BOT} {URL}\n\n{OTHER}", topic=73)
        self.interrupt = "Queued."
        self.poll(event, expected=-signal.SIGKILL)
        self.assertEqual(len(self.jobs()), 1)
        self.poll(event)
        self.assertEqual([r[-1].split("v=")[1] for r in self.downloads()],
                         ["5iSl7R6DtaE", "dQw4w9WgXcQ"])
        self.assertEqual(len(self.paid()), 2)
        self.assertEqual(len(self.media), 8)
        for job in self.jobs():
            self.assertEqual((job["user"], job["chat"], job["topic"], job["message_id"]),
                             (23, GROUP, 73, 1001))
        for method, fields in self.wire:
            if method == "sendMessage":
                self.assertEqual(fields["message_thread_id"], 73)
                self.assertEqual(fields["reply_parameters"]["message_id"], 1001)

    def test_episode_batch_rejections_leave_no_partial_queue(self):
        self.groups("max_pending_per_user=1\n")
        pair = f"{URL} {OTHER}"
        self.poll(update(1, pair, user=99), group(2, "ordinary group conversation " + URL),
                  group(3, f"/pod@OtherBot {pair}"))
        self.assertFalse(self.messages)
        self.poll(group(4, pair, topic=73))
        self.assertIn("Queue full", self.messages[-1])
        reply = next(fields for method, fields in reversed(self.wire) if method == "sendMessage")
        self.assertEqual(reply["message_thread_id"], 73)
        self.assertEqual(reply["reply_parameters"]["message_id"], 1004)
        self.poll(group(5, f"{URL}\nhttps://127.0.0.1/item", topic=73))
        self.assertIn("No episodes queued", self.messages[-1])
        self.poll(dm(6, " ".join(f"https://youtu.be/{i:011}" for i in range(17))))
        self.assertIn("16 distinct", self.messages[-1])
        self.groups("max_queued=1\n")
        self.poll(dm(7, pair))
        self.assertIn("Queue full", self.messages[-1])
        self.assertEqual(self.jobs(), [])
        self.assertEqual(self.calls(), [])


class Documents(TelegramFixture):
    def setUp(self):
        super().setUp()
        self.env.update(TMPDIR=str(self.root), ELEVENLABS_API_KEY="fixture-only")
        self.doc_tools = Path(__file__).with_name("fake_document_tools.py").resolve()
        for tool in ("hymt", "md2audio"):
            (self.bin / tool).unlink()
            (self.bin / tool).symlink_to(self.doc_tools)
        self.chats.update((GROUP, OWNER))
        self.doc_config()
        self.addCleanup(self.assert_no_asr)

    def doc_config(self, options="", telegram=""):
        self.extra = (f"owner_user_id={OWNER}\ndaily_budget_usd=0\nconfirm_over_secs=1\n"
                      + telegram + "[telegram.doc]\n" + options)
        (self.root/"file-limit").write_text("20971520")

    def assert_no_asr(self):
        self.assertFalse(any(row[0] == "elevenlabs" for row in self.calls()))
        self.assertFalse(any("/approve " in msg or "/confirm " in msg for msg in self.messages))
        ledger = self.state/"ledger.json"
        if ledger.exists():
            self.assertFalse(any(json.loads(ledger.read_text()).values()))

    def document(self, n, caption=None, *, chat=ME, user=None, filename="notes.md", body=None):
        body = body if body is not None else f"# Meeting {n}\n\nThe meeting begins at noon.\n".encode()
        fid = f"doc_{n}"
        remote = f"documents/file_{n}{Path(filename).suffix}"
        file = {"file_id": fid, "file_unique_id": f"unique_{n}", "file_size": len(body)}
        self.files[fid] = {**file, "file_path": remote}
        self.file_bodies[remote] = body
        kind = "private" if chat > 0 else "supergroup"
        user = user if user is not None else chat if chat > 0 else 23
        u = update(n, user=user, chat=chat, kind=kind, message_id=1000+n)
        msg = u["message"]
        del msg["text"]
        msg["document"] = {**file, "file_name": filename}
        if caption is not None:
            msg["caption"] = caption
        return u

    def test_doc_auth_caption_and_threaded_group_delivery(self):
        self.member = lambda chat: "creator" if chat == GROUP else "administrator"
        self.poll(self.document(1, chat=98), self.document(2, chat=GROUP-1))
        self.assertNotIn("getFile", self.requests)
        self.assertEqual(self.calls(), [])
        self.assertFalse(self.messages)
        self.poll(self.document(3, "summarize", chat=GROUP))
        self.assertTrue(any("translate" in s.lower() or "译文" in s for s in self.messages))
        self.assertNotIn("getFile", self.requests)
        start = len(self.wire)
        (self.root / "hymt-version").write_text("0.1.0")
        self.poll(self.document(4, "/TrAnSlAtE 译文音频 --to en", chat=GROUP,
                                body="会议将在中午开始。\n".encode()))
        self.assertCountEqual([row[0] for row in self.media], ["document", "audio"])
        doc = next(row[2] for row in self.media if row[0] == "document")
        self.assertIn(b"Translation (en)", doc)
        self.assertTrue(any(re.search(r"\.en\.[a-f0-9]{12}\.hymt-v0\.1\.0\.md$", name)
                            for name in self.upload_names))
        track, = [f["title"] for m, f in self.wire[start:] if m == "sendAudio"]
        self.assertRegex(track.decode(), r"^.+\.en\.[a-f0-9]{12}\.audio-[a-f0-9]{12}\.hymt-v0\.1\.0\.mp3$")
        self.assertEqual(self.file_gets, ["documents/file_4.md"])
        for method, fields in self.wire[start:]:
            if method in ("sendAudio", "sendDocument", "sendMessage"):
                self.assertEqual(int(fields["chat_id"]), GROUP)
                reply = fields.get("reply_parameters")
                if isinstance(reply, bytes):
                    reply = json.loads(reply)
                self.assertEqual(reply["message_id"] if reply else int(fields["reply_to_message_id"]), 1004)

    def test_doc_caption_packages_and_required_tools(self):
        for n, (caption, docs, audios) in enumerate([
                (None, 1, 1), ("原文音频", 0, 1), ("/tr zh", 1, 0), ("全套", 1, 2),
                ("ORIG-AUDIO translate en", 1, 1), ("/translate /tr-audio", 1, 1)], 1):
            with self.subTest(caption=caption):
                before, sent = len(self.calls()), len(self.media)
                self.poll(self.document(n, caption))
                media = self.media[sent:]
                self.assertCountEqual([row[0] for row in media], ["audio"]*audios + ["document"]*docs)
                tools = [row[0] for row in self.calls()[before:]]
                self.assertCountEqual(tools, ["md2audio"]*audios + ["hymt"]*docs)
                if docs:
                    target = "en" if caption == "ORIG-AUDIO translate en" else "zh"
                    self.assertIn(f"Translation ({target})".encode(),
                                  next(row[2] for row in media if row[0] == "document"))

    def test_group_document_full_delivery_resumes_after_original_transcript(self):
        self.doc_config(f"full_delivery_chats=[{GROUP}]\ndefault_target='zh'\n")
        # The first two tools must meet at the FIFO. Serial execution times out.
        os.mkfifo(self.root/"overlap")
        body = ("# 会议\n\n" + "讨论下次会议的时间。\n" * 200 + "## 参考文献\n\n附录仍然需要朗读。\n").encode()
        request = self.document(1, "📄 会议记录 https://example.org/notes", chat=GROUP, body=body)
        request["message"].update(forward_origin={"type": "hidden_user", "sender_user_name": "Author",
                                                   "date": 12345}, is_topic_message=True, message_thread_id=12)
        request["message"]["chat"]["is_forum"] = True
        self.reject = [("audio", 400)]
        self.poll(request)
        self.assertEqual(self.job()["status"], "Failed")
        self.assertEqual([row[2] for row in self.media], [body])
        self.assertEqual(self.upload_names[0], "notes.original.md")
        first = self.calls()
        self.assertCountEqual([row[0] for row in first], ["md2audio", "hymt"])
        self.assertIn("zh-CN-YunyangNeural", next(row for row in first if row[0] == "md2audio"))
        (self.root/"overlap").unlink()
        request["update_id"] = 2
        request["message"]["message_id"] = 1002
        self.assertNotIn("cached ASR", self.poll(request).stderr)
        self.assertEqual(self.job()["status"], "Done")
        self.assertEqual([row[0] for row in self.media], ["document", "audio", "document", "audio"])
        self.assertEqual(self.media[2][2], b"Translation (en)\n" + body)
        self.assertEqual(self.calls()[:-1], first)
        self.assertEqual(self.calls()[-1][0], "md2audio")
        self.assertIn("en-US-JennyNeural", self.calls()[-1])
        for method, fields in self.wire:
            if method in ("sendAudio", "sendDocument"):
                self.assertEqual(int(fields["message_thread_id"]), 12)
        before = len(self.calls())
        before_wire = len(self.wire)
        cursor = self.state/"offset"
        previous = cursor.read_bytes()
        request["update_id"] = 3
        request["message"]["message_id"] = 1003
        self.poll(request)
        self.assertEqual([row[0] for row in self.media[4:]], ["document", "audio", "document", "audio"])
        refresh, = self.calls()[before:]
        self.assertEqual(refresh[:2], ["hymt", "translate-doc"])
        self.assertNotIn("--no-cache", refresh)
        for method, fields in self.wire[before_wire:]:
            if method in ("sendAudio", "sendDocument"):
                reply = fields["reply_parameters"]
                self.assertEqual((json.loads(reply) if isinstance(reply, bytes) else reply)["message_id"], 1003)
                self.assertEqual(int(fields["message_thread_id"]), 12)
        # A replay from before the offset was committed is not a new request.
        cursor.write_bytes(previous)
        self.poll(request)
        self.assertEqual(len(self.media), 8)
        self.assertEqual(len(self.calls()), before + 1)
        self.assertEqual(self.file_gets, ["documents/file_1.md"])

    def test_group_document_resubmission_refreshes_changed_translation(self):
        self.doc_config(f"full_delivery_chats=[{GROUP}]\n")
        request = self.document(1, chat=GROUP)
        self.poll(request)
        self.assertEqual(self.job()["status"], "Done")
        before = len(self.calls())
        self.assertEqual(self.upload_names[:2], ["notes.original.md", "notes.original.mp3"])
        self.assertTrue(all(n.startswith("中文⧸会议纪要.zh.") for n in self.upload_names[2:]))
        self.assertEqual((self.root/"title-calls").read_text().splitlines(), ["notes"])
        # A newer result from HYMT invalidates only the translated speech.
        self.env["TRANSLATION_SUFFIX"] = "Revised translation."
        request["update_id"] = 2
        request["message"]["message_id"] = 1002
        self.poll(request)
        self.assertEqual(self.job()["status"], "Done")
        self.assertEqual([row[0] for row in self.media[4:]], ["document", "audio", "document", "audio"])
        self.assertEqual(self.media[6][2], self.media[2][2] + b"Revised translation.")
        self.assertIsInstance(self.media[7][2], bytes)
        self.assertNotEqual(self.media[7][2], self.media[3][2])
        refresh, speech = self.calls()[before:]
        self.assertEqual(refresh[:2], ["hymt", "translate-doc"])
        self.assertNotIn("--no-cache", refresh)
        self.assertEqual(speech[:2], ["md2audio", "synth"])
        self.assertIn("zh-CN-YunyangNeural", speech)
        self.assertEqual(self.file_gets, ["documents/file_1.md"])

        # The same bytes under another Telegram ID and filename share both audio blobs.
        before = len(self.calls())
        self.poll(self.document(3, chat=GROUP, filename="renamed.md",
                                body=self.file_bodies["documents/file_1.md"]))
        self.assertEqual([c[0] for c in self.calls()[before:]], ["hymt"])
        self.assertEqual((self.root/"title-calls").read_text().splitlines(), ["notes", "renamed"])
        original_and_revised = self.media[:2] + self.media[6:8]
        self.assertEqual([m[2] for m in self.media[8:]], [m[2] for m in original_and_revised])
        self.assertFalse(any(n.endswith(".srt") for n in self.upload_names))

    def test_group_document_full_delivery_is_scoped_and_keeps_selectors(self):
        (self.bin / "anydoc").symlink_to(self.doc_tools)
        self.doc_config(f"full_delivery_chats=[{GROUP}, {GROUP-2}]\n")
        self.chats.add(GROUP-1)
        self.member = lambda chat: "administrator" if chat == GROUP-2 else "creator"
        self.poll(self.document(1, chat=GROUP-2), self.document(2, "/all@OtherBot", chat=GROUP))
        self.assertFalse(self.file_gets)
        for n, (chat, name, caption, kinds) in enumerate([
                (GROUP, "notes.PDF", None, ["document", "audio", "document", "audio"]),
                (GROUP, "talk.docx", "https://example.org/talk", ["document", "audio", "document", "audio"]),
                (GROUP, "talk.md", f"/tr@{BOT} --to en", ["document"]),
                (GROUP-1, "notes.md", None, ["document", "audio"]),
                (ME, "notes.md", None, ["document", "audio"])], 3):
            with self.subTest(chat=chat, caption=caption):
                request = self.document(n, caption, chat=chat, filename=name)
                request["message"]["forward_origin"] = {"type": "hidden_user", "sender_user_name": "Author",
                                                        "date": 12345}
                before = len(self.media)
                self.poll(request)
                sent = self.media[before:]
                self.assertEqual([row[0] for row in sent], kinds)
                if len(kinds) == 4:
                    self.assertIn(b"Converted fixture", sent[0][2])
                    self.assertEqual(sent[2][2], b"Translation (zh)\n" + sent[0][2])
                elif chat == GROUP:
                    self.assertIn(b"Translation (en)", sent[0][2])

    def large_transfer(self):
        self.cap = 50_000_000
        helper = self.bin/"transfer"
        helper.write_text(f"""#!/usr/bin/python3
import json, os, sys
from pathlib import Path
assert len(sys.argv) == 1
assert not {{"POD2NOTION_TELEGRAM_TOKEN", "ELEVENLABS_API_KEY"}}.intersection(os.environ)
req = json.load(sys.stdin)
token = req.pop("bot_token")
assert token == {TOKEN!r}
with Path(__file__).with_suffix(".log").open("a") as log:
    print(json.dumps(req), file=log)
size = req["expected_size"]
if req["action"] == "download":
    assert size == 20_000_001
    if req["file_unique_id"] == "short":
        sys.stdout.buffer.write(b"short")
    else:
        sys.stdout.buffer.write(b"x" * size)
        if req["file_unique_id"] == "failed":
            sys.exit(token)  # Failure diagnostics must not reach logs or the chat.
else:
    assert req["action"] == "send_document"
    assert Path(req["path"]).stat().st_size == size
    print(json.dumps(dict(chat_id=req["chat_id"], thread_id=req["thread_id"],
                          message_id=30001, size=size)))
""")
        helper.chmod(0o700)
        self.doc_config("max_document_bytes=2000000000\n",
                        f"large_file_transfer='{helper}'\nmax_audio_input_bytes=2000000000\n")
        (self.root/"file-limit").write_text("2000000000")
        (self.bin/"anydoc").symlink_to(self.doc_tools)
        return helper.with_suffix(".log")

    def test_large_transfer_requires_trusted_helper_and_cloud_mode(self):
        log = self.large_transfer()
        helper = self.bin/"transfer"
        if MODE == "cloud":
            helper.chmod(0o775)
        failed = self.poll(expected=1)
        self.assertIn("large_file_transfer", failed.stderr)
        self.assertFalse(self.requests)
        self.assertFalse(log.exists())
        if MODE == "cloud":
            helper.chmod(0o755)
            self.poll()

    @unittest.skipUnless(MODE == "cloud", "large-file helper is cloud-only")
    def test_large_transfer_checks_admission_and_rejects_failed_or_short_output(self):
        log = self.large_transfer()
        private = self.document(1, chat=98)
        private["message"]["document"]["file_size"] = 20_000_001
        over = self.document(2, chat=GROUP)
        over["message"]["document"]["file_size"] = 2_000_000_001
        self.poll(private, over)
        self.assertFalse(log.exists())
        broken = self.document(3, "/tr", filename="bad.pdf")
        broken["message"]["document"].update(file_size=20_000_001, file_unique_id="failed")
        voice = self.document(4)
        voice["message"]["voice"] = voice["message"].pop("document")
        voice["message"]["voice"].update(file_size=20_000_001, file_unique_id="short")
        self.poll(broken, voice)
        self.assertCountEqual([json.loads(line)["file_unique_id"] for line in log.read_text().splitlines()],
                              ["failed", "short"])
        self.assertNotIn("getFile", self.requests)
        self.assertNotIn(TOKEN, repr(self.wire))
        self.assertFalse(self.calls())
        self.assertFalse(self.media)
        self.assertFalse(list(self.state.glob("documents/*/input/receipt.json")))
        self.poll(self.document(5, "/tr"))
        self.assertEqual(self.file_gets, ["documents/file_5.md"])
        self.assertEqual(len(self.media), 1)
        self.assertEqual(len(log.read_text().splitlines()), 2)

    @unittest.skipUnless(MODE == "cloud", "large-file helper is cloud-only")
    def test_large_transfer_group_document_round_trip(self):
        log = self.large_transfer()
        # Simulate a compact PDF expanding beyond the hosted upload cap.
        translator = self.bin/"hymt"
        translator.unlink()
        translator.write_text("""#!/usr/bin/python3
import sys
if '--version' in sys.argv:
    sys.exit(2)
with open(sys.argv[sys.argv.index('--output')+1], 'wb') as out:
    out.write(b'# Transcript')
    out.truncate(50_000_001)
""")
        translator.chmod(0o700)
        item = self.document(1, "/tr", chat=GROUP, filename="article.pdf")
        item["message"]["document"]["file_size"] = 20_000_001
        item["message"].update(is_topic_message=True, message_thread_id=44)
        self.poll(item)
        self.assertNotIn("getFile", self.requests)
        self.assertNotIn("sendDocument", self.requests)
        download, upload = map(json.loads, log.read_text().splitlines())
        self.assertEqual(download, dict(action="download", chat_id=GROUP, message_id=1001,
                                        sender_id=23, file_unique_id="unique_1", expected_size=20_000_001))
        self.assertEqual((upload["chat_id"], upload["thread_id"], upload["reply_to_message_id"]),
                         (GROUP, 44, 1001))
        self.assertEqual(upload["expected_size"], 50_000_001)
        job = self.job()
        self.assertEqual(job["status"], "Done")
        sent, = job["sent"]
        self.assertTrue(sent["delivered"])
        self.assertEqual(sent["filename"], upload["filename"])
        # A document-only HYMT build cannot translate a standalone filename.
        self.assertTrue(sent["filename"].startswith("article.zh."))

    def test_doc_limits_before_download(self):
        self.doc_config("max_document_bytes=64\n", "max_pending_per_user=1\nmax_queued=2\nmax_jobs=2\n")
        (self.root/"file-limit").write_text("64")
        self.poll(self.document(1, body=b"notes " * 20))
        self.assertFalse(self.file_gets)
        self.assertFalse(self.calls())
        self.assertTrue(self.messages)
        # Admit only the first document for this requester in one undrained batch.
        self.poll(self.document(2, "/tr", chat=GROUP), self.document(3, "/tr", chat=GROUP))
        self.assertEqual(self.file_gets, ["documents/file_2.md"])
        self.poll(self.document(4, "/tr", chat=GROUP, user=24))
        self.assertEqual(self.file_gets[-1], "documents/file_4.md")
        self.poll(self.document(5, "/tr", chat=GROUP, user=24))
        self.assertEqual(len(self.file_gets), 2)  # retained job history is full
        self.doc_config(telegram="max_data_bytes=1\n")
        self.poll(self.document(6, "/tr", chat=GROUP))
        self.assertEqual(len(self.file_gets), 2)

    def test_doc_queue_limit_applies_to_already_polled_updates(self):
        first = self.document(1, "/tr", chat=GROUP)
        second = self.document(2, "/tr", chat=GROUP, user=24)
        def batch(offset):
            if offset == 0:
                self.doc_config(telegram="max_queued=1\n")
                self.write_config()
                return 200, [first, second]
            return 503, []
        self.poll_response = batch
        self.poll(continuous=True, expected=1)
        self.assertEqual(self.file_gets, ["documents/file_1.md"])
        self.assertEqual(len(self.media), 1)

    def test_doc_xdg_reload_in_one_worker(self):
        self.config = self.root/"xdg/pod2notion/config.toml"
        self.config.parent.mkdir(parents=True)
        self.explicit_config = False
        self.env["XDG_CONFIG_HOME"] = str(self.root/"xdg")
        self.doc_config("enabled=false\n")
        first, second, third = (self.document(n) for n in (1, 2, 3))

        def batch(offset):
            if offset == 0:
                return 200, [first]
            if offset == 2:
                self.assertFalse(self.file_gets)
                self.doc_config('default_outputs=["orig_audio"]\n')
                self.write_config()
                return 200, [second]
            if offset == 3:
                self.assertEqual([row[0] for row in self.media], ["audio"])
                self.doc_config('default_outputs=["translate"]\ndefault_target="en"\n')
                self.write_config()
                return 200, [third]
            return 503, []

        self.poll_response = batch
        self.poll(continuous=True, expected=1)
        self.assertEqual(self.requests.count("getMe"), 1)
        self.assertEqual(self.file_gets, ["documents/file_2.md", "documents/file_3.md"])
        self.assertEqual([row[0] for row in self.media], ["audio", "document"])
        self.assertIn(b"Translation (en)", self.media[-1][2])

    def test_doc_expired_download_is_retried_with_renewed_file_id(self):
        u = self.document(1, "/tr")
        record = self.files["doc_1"]
        old = record["file_path"]
        body = self.file_bodies.pop(old)
        self.poll(u)
        self.assertEqual(self.job()["status"], "Failed")
        self.assertFalse(self.media)
        # Telegram's file_unique_id survives a forwarded/reposted document even if its file_id changes.
        retry = self.document(2, "/tr", body=body)
        for obj in (retry["message"]["document"], self.files["doc_2"]):
            obj["file_unique_id"] = record["file_unique_id"]
        new = self.files["doc_2"]["file_path"]
        self.poll(retry)
        self.assertEqual(self.file_gets, [old, new])
        self.assertEqual([f["file_id"] for m, f in self.wire if m == "getFile"], ["doc_1", "doc_2"])
        self.assertEqual(len(list((self.state/"jobs").glob("*.json"))), 1)
        self.assertEqual(self.job()["status"], "Done")
        self.assertEqual(len(self.media), 1)
        self.assertIn(body.strip(), self.media[0][2])
        retry["update_id"] = 3
        retry["message"]["message_id"] = 1003
        self.poll(retry)
        self.assertEqual(self.file_gets, [old, new])
        self.assertEqual([row[0] for row in self.media], ["document", "document"])
        self.assertEqual([call[0] for call in self.calls()], ["hymt", "hymt"])

    def test_doc_split_receipts_survive_restart_and_update_replay(self):
        self.cap = 14000
        self.doc_config(telegram="retry_upload_bytes=11000\n")
        u = self.document(1, "/all")
        cursor = self.state/"offset"
        self.poll()
        cursor_before = cursor.read_bytes() if cursor.exists() else None
        # First audio gets a 413. Interrupt before accepting its second smaller part.
        self.reject = [("audio", 413)]
        interrupted = []
        def stop_before_second_part(method, fields):
            if method == "sendAudio" and not interrupted and any(r[0] == "audio" for r in self.media):
                interrupted.append(fields["audio"])
                os.kill(self.process.pid, signal.SIGKILL)
                return 503
            return 200
        self.delivery_status = stop_before_second_part
        self.poll(u, expected=-signal.SIGKILL)
        first = [r for r in self.media if r[0] == "audio"]
        self.assertEqual(len(first), 1)
        self.assertIsInstance(first[0][2], bytes)
        self.assertLessEqual(len(first[0][2]), 11000)
        self.assertTrue(interrupted)
        self.delivery_status = lambda *_: 200
        self.poll(u)
        audio = [r for r in self.media if r[0] == "audio"]
        self.assertGreaterEqual(len(audio), 4)
        self.assertEqual([r[2] for r in audio].count(first[0][2]), 1)
        self.assertIn(interrupted[0], [r[2] for r in audio[1:]])
        self.assertEqual(sum(r[0] == "document" for r in self.media), 1)
        self.assertCountEqual([row[0] for row in self.calls()], ["hymt", "md2audio", "md2audio"])
        before = list(self.media), list(self.file_gets), self.calls()
        # Restore pre-ack cursor while keeping the completed job and its output receipts.
        if cursor_before is None:
            cursor.unlink()
        else:
            cursor.write_bytes(cursor_before)
        self.poll(u)
        self.assertEqual((self.media, self.file_gets, self.calls()), before)

    def test_doc_scanned_pdf_requires_explicit_hosted_ocr(self):
        (self.bin/"anydoc").symlink_to(self.doc_tools)
        (self.root/"scanned").touch()
        self.poll(self.document(1, "/tr", filename="first.pdf", body=b"%PDF-1.4\nFirst scan"))
        self.assertEqual([row[0] for row in self.calls()], ["anydoc"])
        self.assertFalse(self.media)
        self.assertTrue(any("requires OCR" in msg for msg in self.messages))
        self.doc_config("ocr_hosted=true\n")
        self.poll(self.document(2, "/tr", filename="second.pdf", body=b"%PDF-1.4\nSecond scan"))
        self.assertCountEqual([row[0] for row in self.calls()], ["anydoc", "anydoc", "hymt"])
        self.assertEqual(len(self.media), 1)
        self.assertIn(b"Converted fixture", self.media[0][2])

    @unittest.skipUnless(MODE == "local", "absolute Bot API paths are local-mode only")
    def test_doc_absolute_path_requires_configured_local_file_root(self):
        files = self.root/"bot-storage"
        files.mkdir()
        path = files/"notes.md"
        path.write_text("# Local file\n\nThis is a meeting agenda.\n")
        for n in (1, 2):
            u = self.document(n, "/tr", body=path.read_bytes())
            self.files[f"doc_{n}"]["file_path"] = str(path)
            if n == 2:
                self.doc_config(f'local_file_root="{files}"\n')
            self.poll(u)
            if n == 1:
                self.assertFalse(self.media)
                self.assertFalse(self.calls())
        self.assertFalse(self.file_gets)
        self.assertEqual(len(self.media), 1)
        self.assertIn(b"This is a meeting agenda.", self.media[0][2])


if __name__ == "__main__":
    unittest.main()
