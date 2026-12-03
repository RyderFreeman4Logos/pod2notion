"""Exercise the actual poller, multipart client, checkpoints and codecs against loopback."""
import email
import email.policy
import json
import os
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


def update(n, text=URL, user=ME, chat=ME, kind="private"):
    return dict(update_id=n, message=dict(text=text, chat=dict(type=kind, id=chat),
                                          **{"from": dict(id=user, is_bot=False)}))


class Delivery(unittest.TestCase):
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
        self.media = []
        self.messages = []
        self.reject = []
        self.requests = []
        self.errors = []
        self.times = []
        self.interrupt = None
        self.cap = 40000
        self.extra = ""
        self.chat_allow = ME
        self.data = self.root / "data"
        self.state = self.data / "telegram/bots/42"
        self.config = self.root / "config.toml"
        self.env = {k: os.environ[k] for k in ["TMPDIR", "TMP", "TEMP"] if k in os.environ}
        self.env.update(HOME=tmp.name, PATH=str(self.bin), MOCK_ROOT=tmp.name,
                        POD2NOTION_TELEGRAM_TOKEN=TOKEN, NO_PROXY="*", no_proxy="*")
        if MODE == "local":
            self.env.update(NO_PROXY="", no_proxy="", http_proxy="http://127.0.0.1:1")
        (self.root/"short").touch()
        for ext, rate in [("input.m4a", "128k"), ("tts.mp3", "48k")]:
            subprocess.run(["ffmpeg", "-v", "error", "-f", "lavfi", "-i",
                            "anoisesrc=sample_rate=44100:duration=4:seed=9",
                            "-b:a", rate, self.root/ext], check=True)
        case = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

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
                        fields = {p.get_param("name", header="content-disposition"):
                                  p.get_payload(decode=True) for p in msg.iter_parts()}
                    else:
                        fields = json.loads(body or b"{}")
                    status = 200
                    if method == "getMe":
                        result = {"id": 42}
                    elif method == "getUpdates":
                        case.assertEqual(fields["allowed_updates"], ["message"])
                        if case.poll_response:
                            status, result = case.poll_response(fields["offset"])
                        else:
                            result = case.updates[:fields["limit"]]
                    else:
                        case.assertEqual(int(fields["chat_id"]), ME)
                        case.assertIn(fields["protect_content"], [True, b"true"])
                        if method == "sendMessage":
                            case.messages.append(fields["text"])
                            result = {}
                        else:
                            key = {"sendAudio":"audio", "sendDocument":"document"}[method]
                            file = fields[key]
                            if isinstance(file, bytes):
                                case.assertLessEqual(len(file), case.cap)
                                case.assertGreater(len(file), 0)
                            else:
                                case.assertTrue(file.startswith("fid"))
                            label = fields["caption"]
                            if isinstance(label, bytes):
                                label = label.decode()
                            stage = label.split()[2]
                            case.assertEqual(key, "audio" if stage in ("OriginalAudio", "Speech") else "document")
                            case.times.append((stage, time.monotonic()))
                            if case.reject and case.reject[0][0] == stage:
                                _, status = case.reject.pop(0)
                            if status == 200:
                                case.media.append((stage, label, file, case.calls()))
                                if case.interrupt == stage:
                                    case.interrupt = None
                                    os.kill(case.process.pid, signal.SIGKILL)
                            result = {"chat":{"id": ME}, key:{"file_id": f"fid{len(case.media)}"}}
                    reply = {"ok":True, "result":result}
                    if status != 200:
                        reply = {"ok":False, "error_code":status, "description":TOKEN,
                                 "parameters":{"retry_after":0 if method == "getUpdates" else 1}}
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
import subprocess, sys
data = sys.stdin.read()
assert data.startswith('url = "{expected}/bot{TOKEN}/')
assert all({TOKEN!r} not in s for s in sys.argv)
raise SystemExit(subprocess.run([{shutil.which('curl')!r}, *sys.argv[1:]],
    input=data.replace({expected!r},{self.origin!r},1).encode()).returncode)
""")
        curl.chmod(0o700)

    def calls(self):
        log = self.root/"calls"
        return [json.loads(l) for l in log.read_text().splitlines()] if log.exists() else []

    def paid(self):
        return [r for r in self.calls() if r[:3] == ["elevenlabs","speech-to-text","convert"]
                and "--dry-run" not in r]

    def poll(self, *updates, expected=0, continuous=False):
        self.updates = list(updates)
        self.config.write_text(f"[telegram]\nmode='{MODE}'\nallowed_users=[17]\n"
                               f"allowed_chats=[{self.chat_allow}]\nmax_upload_bytes={self.cap}\n"
                               + (f"endpoint='{self.origin}'\n" if MODE == "local" else "")
                               + self.extra)
        args = [] if continuous else ["--once"]
        p = self.call("telegram", "run", *args, expected=expected)
        self.assertEqual(self.errors, [])
        self.assertNotIn(TOKEN, p.stdout+p.stderr)
        return p

    def call(self, *args, expected=0):
        self.process = subprocess.Popen([APP, "--config", self.config, "--data-dir", self.data, *args],
                                        cwd=self.root, env=self.env, stdout=subprocess.PIPE,
                                        stderr=subprocess.PIPE, text=True)
        stdout, stderr = self.process.communicate(timeout=60)
        p = subprocess.CompletedProcess(args, self.process.returncode, stdout, stderr)
        self.assertEqual(p.returncode, expected, p.stderr)
        return p

    def job(self):
        return json.loads(next((self.state/"jobs").glob("*.json")).read_text())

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
                # A plain duplicate and an unauthorized command must leave the failed job alone.
                self.assertEqual(self.job()["status"], "Failed")
                batch = [update(3), update(4, "/resume " + URL, user=99)]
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
        self.poll(update(700))
        cursor = self.state/"offset"
        # A new sequence can even start with the same ID as a completed job.
        saved = json.loads(cursor.read_text())
        saved["received_at"] -= 8*24*3600
        cursor.write_text(json.dumps(saved))
        def after_idle(offset):
            self.assertEqual(offset, 0)
            return 200, [update(700, "/resend " + URL)]
        self.poll_response = after_idle
        self.poll()
        self.assertEqual(len(self.media), 8)
        self.assertTrue(all(isinstance(m[2], str) for m in self.media[4:]))

        # Restore the cursor from before an accepted command, leaving its durable job untouched.
        before_ack = cursor.read_bytes()
        self.poll_response = None
        self.poll(update(701, "/resend " + URL))
        self.assertEqual(len(self.media), 12)
        cursor.write_bytes(before_ack)
        self.poll(update(701, "/resend " + URL))
        self.assertEqual(len(self.media), 12)
        self.assertEqual(len(self.paid()), 1)

    def test_random_reuse_is_explicit_and_fixed_per_speaker(self):
        (self.root/"short").unlink()
        (self.root/"split-speakers").touch()
        voices = ["zh-CN-YunyangNeural", "zh-TW-HsiaoChenNeural"]
        self.extra = f"voices={json.dumps(voices)}\n"
        failed = self.poll(update(1))
        self.assertIn("4 speakers, 2 distinct voices", failed.stderr)
        self.assertEqual(self.job()["stage"], "TTS")
        self.assertFalse(any(row[0] == "md2audio" for row in self.calls()))

        self.extra += "random_reuse=true\n"
        (self.root/"lose-audio").touch()
        self.poll(update(2, "/resume " + URL))
        def cast():
            call = [row for row in self.calls() if row[0] == "md2audio"][-1]
            return Path(call[call.index("--speaker-config") + 1]).read_text()
        first = cast()
        self.assertEqual(first.count("voice = "), 4)
        for voice in voices:
            self.assertIn(f'voice = "{voice}"', first)
        self.poll(update(3, "/resume " + URL))
        self.assertEqual(self.job()["status"], "Done")
        self.assertEqual(cast(), first)
        self.assertEqual(len(self.paid()), 1)

        before = list(self.requests)
        for local in ("false", "true"):
            self.extra = f"random_reuse=true\nsingle_voice=true\nlocal_tts={local}\n"
            self.assertIn("random_reuse", self.poll(expected=1).stderr)
        self.assertEqual(self.requests, before)

    def test_incremental_resume_and_resend(self):
        self.reject = [("OriginalAudio", 413), ("Translation", 429), ("Speech", 403)]
        self.extra = 'retry_upload_bytes=14000\nsingle_voice=true\nlocal_tts=true\nvolume="1.50"\n'
        self.poll(update(1))
        self.assertEqual(self.job()["status"], "Failed")
        audio = [m for m in self.media if m[0] == "OriginalAudio"]
        self.assertGreater(len(audio), 1)
        for i, (_, caption, file, calls) in enumerate(audio):
            self.assertIn(f"({i+1}/{len(audio)})", caption)
            self.assertLessEqual(len(file), 14000)
            self.assertFalse(any(row[0] == "elevenlabs" for row in calls))
        self.assertEqual([m[0] for m in self.media[len(audio):]], ["Transcript", "Translation"])
        transcript, translation = self.media[-2:]
        self.assertIn(b"END OF TRANSCRIPT", transcript[2])
        self.assertNotIn("hymt", [row[0] for row in transcript[3]])
        self.assertIn(b"Schema: translated-v1", translation[2])
        self.assertNotIn("md2audio", [row[0] for row in translation[3]])
        retries = [t for s,t in self.times if s=="Translation"]
        self.assertGreaterEqual(retries[1]-retries[0], 1)
        before = self.calls()
        self.poll(update(1), update(2, "/resume " + URL))
        self.assertEqual(self.job()["status"], "Done")
        self.assertEqual(self.media[-1][0], "Speech")
        self.assertEqual(self.calls(), before)
        self.assertEqual(len(self.paid()), 1)
        self.assertIn("--local-tts", next(r for r in before if r[0] == "md2audio"))
        self.assertNotIn("ntn", [r[0] for r in before])
        n = len(self.media)
        self.poll(update(3, "https://www.youtube.com/watch?v=5iSl7R6DtaE&t=40"))
        self.assertEqual(len(self.media), n)
        self.poll(update(4, "/resend " + URL))
        self.assertEqual(self.job()["status"], "Done")
        self.assertEqual(len(self.paid()), 1)
        self.assertEqual(len(self.media[n:]), n)
        self.assertTrue(all(isinstance(m[2], str) for m in self.media[n:]))
        self.assertEqual(len(list((self.state/"jobs").glob("*.json"))), 1)

    def test_stage_failures_unknown_asr_and_retention(self):
        self.extra = "max_queued=1\n"
        (self.root/"lose-asr").touch()
        self.poll(update(1))
        self.assertEqual(self.job()["stage"], "ASR")
        self.poll(update(2, "/resume " + URL))
        self.assertEqual(len(self.paid()), 1)
        ep = next((self.data/"episodes").iterdir())
        self.call("resume", ep.name, "--recover-id", "fixture", "--no-notion")
        (ep/"download/source.m4a").unlink()
        (self.root/"lose-translation").touch()
        self.poll(update(3, "/resume " + URL))
        self.assertEqual(self.job()["stage"], "translation")
        self.assertTrue((ep/"download/source.m4a").is_file())
        (self.root/"lose-audio").touch()
        self.poll(update(4, "/resume " + URL))
        self.assertEqual(self.job()["stage"], "TTS")
        self.poll(update(5, "/resume " + URL))
        self.assertEqual(self.job()["status"], "Done")
        self.assertEqual([r[0] for r in self.media], ["OriginalAudio","Transcript","Translation","Speech"])
        self.assertEqual(len(self.paid()), 1)

    def test_killed_after_remote_accept_and_optional_publication(self):
        self.extra = f'notion_parent="page:{"1"*32}"\nmax_queued=1\nmax_jobs=1\n'
        (self.root/"pages").write_text(json.dumps({"1"*32: {"id":"1"*32}}))
        self.interrupt = "Transcript"
        self.poll(update(1), expected=-signal.SIGKILL)
        self.assertEqual(self.job()["status"], "Pending")
        self.assertEqual([m[0] for m in self.media], ["OriginalAudio", "Transcript"])
        self.assertEqual(len(self.paid()), 1)
        # A failed optional publisher cannot prevent all four artifacts reaching the user.
        (self.bin/"ntn").unlink()
        self.poll(update(1))
        self.assertEqual([m[0] for m in self.media],
                         ["OriginalAudio", "Transcript", "Transcript", "Translation", "Speech"])
        self.assertEqual(self.job()["stage"], "publication")
        self.assertEqual(self.job()["status"], "Failed")
        (self.bin/"ntn").symlink_to(Path(__file__).with_name("fake_cli.py").resolve())
        result = self.poll(update(2, "/resume " + URL))
        self.assertEqual(self.job()["status"], "Done", result.stderr)
        self.assertTrue(self.messages[-1].startswith("https://notion.so/"))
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
        (next((self.data/"episodes").iterdir())/"download/source.m4a").unlink()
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


if __name__ == "__main__":
    unittest.main()
