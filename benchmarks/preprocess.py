#!/usr/bin/env python3
"""Compare limited FFmpeg treatments using local PocketSphinx and fixed references."""
import argparse
from array import array
import hashlib
import json
from pathlib import Path
import re
import subprocess
import tempfile
import time
import sys
import wave

from fidelity import evaluate, words

FLEURS = Path(__file__).with_name("fleurs-en-us-v1.json")
SECOND = "Do not send the blue folder until Jill confirms the code."
FORMATS = "wav"
DENOISE = "apad=pad_dur=0.025,afftdn=nf=-35:tn=0,atrim=start=0.025,asetpts=PTS-STARTPTS"
RESAMPLE = "aresample=22050"


def file_hash(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def wav_input(source):
    if not source.is_file():
        raise ValueError(f"expected a regular WAV: {source}")
    return ["-protocol_whitelist", "file", "-format_whitelist", FORMATS, "-i", str(source.resolve())]


def ffmpeg(*args, quiet="error"):
    return subprocess.run(["ffmpeg", "-nostdin", "-hide_banner", "-v", quiet, *args],
                          capture_output=True, text=True, check=True)


def audio_info(path):
    probe = subprocess.check_output(["ffprobe", "-v", "error", "-select_streams", "a:0",
                                     "-show_entries", "stream=codec_name,sample_rate,channels,duration_ts,time_base",
                                     "-of", "json", *wav_input(path)], text=True)
    stream, = json.loads(probe)["streams"]
    rate, channels, frames = int(stream["sample_rate"]), stream["channels"], stream["duration_ts"]
    if (not stream["codec_name"].startswith("pcm_") or stream["time_base"] != f"1/{rate}" or
            not 0 < frames <= rate * 60 or channels not in (1, 2)):
        raise ValueError("expected at most 60 seconds of mono or stereo PCM WAV")
    return dict(sha256=file_hash(path), rate=rate, channels=channels, frames=frames,
                seconds=frames/rate)


def make(path, args):
    start = time.monotonic()
    ffmpeg(*args, "-c:a", "pcm_s16le", "-flags:a", "+bitexact", "-fflags", "+bitexact",
           "-f", "wav", "-n", path)
    return time.monotonic() - start


def peak(path):
    output = ffmpeg(*wav_input(path), "-af", "volumedetect", "-f", "null", "-", quiet="info")
    value = re.search(r"max_volume: (-?[0-9.]+) dB", output.stderr)
    return float(value[1])


def verify_timing(base, derived, output_channels):
    if (derived["channels"] != output_channels or
            abs(derived["seconds"]-base["seconds"]) > 1/min(base["rate"], derived["rate"])):
        raise ValueError("variant changed duration or channel count")


def verify_filter_timing(folder, rate):
    # FFmpeg afftdn delays samples with unchanged PTS. Two known clicks check the compensation.
    markers = (rate//4, rate*3//4)
    samples = array("h", [0]) * rate
    for marker in markers:
        samples[marker] = 16000
    if sys.byteorder != "little":
        samples.byteswap()
    source = folder/f"timing-{rate}.wav"
    with wave.open(str(source), "wb") as stream:
        stream.setparams((1, 2, rate, 0, "NONE", "not compressed"))
        stream.writeframes(samples.tobytes())
    shifts = {}
    for name, treatment, effective in (("gain", "volume=6dB", rate),
                                       ("denoise", DENOISE, rate), ("resample", RESAMPLE, 22050)):
        pcm = subprocess.check_output(["ffmpeg", "-nostdin", "-v", "error", *wav_input(source),
                                       "-af", treatment, "-f", "s16le", "-"])
        samples = array("h")
        samples.frombytes(pcm)
        if sys.byteorder != "little":
            samples.byteswap()
        if len(samples) != effective:
            raise ValueError(f"{name} changed the synthetic timing fixture duration")
        delays = []
        for marker in markers:
            expected = marker/rate*effective
            radius = effective//10
            found = max(range(int(expected)-radius, int(expected)+radius),
                        key=lambda index: abs(samples[index]))
            if not samples[found] or abs(found-expected) > 1:
                raise ValueError(f"{name} shifted or lost a timing marker at {rate} Hz")
            delays.append(round((found-expected)/effective, 9))
        shifts[name] = delays
    return shifts


def evaluate_audio(case, source, model_filter, record, tracks=(), detail=False):
    recognized = []
    counts = []
    for path in tracks or [source]:
        start = time.monotonic()
        output = ffmpeg(*wav_input(path), "-af", model_filter, "-f", "null", "-")
        recognized.append(" ".join(line.partition("=")[2] for line in output.stdout.splitlines()
                                   if line.startswith("lavfi.asr.text=")))
        counts.append(round(time.monotonic() - start, 6))
    hypothesis = " ".join(recognized).strip()
    metrics = evaluate({**case, "candidate": hypothesis})
    critical = [{"kind": row["kind"], "reference_indices": [row["start"], row["end"]],
                 "errors": row["errors"]} for row in metrics["critical_spans"]]
    record.update(word=metrics["word"], character=metrics["character"], critical_spans=critical,
                  recognition_wall_seconds=counts, billed_usd=0,
                  hypothesis_sha256=hashlib.sha256(hypothesis.encode()).hexdigest())
    if detail:
        record["hypothesis"] = hypothesis
    return record


def evaluate_condition(case, source, folder, model_filter, detail=False, isolated=False):
    original = audio_info(source)
    level = peak(source)
    gain = min(6., max(0., -1. - level))
    variants = {"untouched": None, "gain": f"volume={gain:.1f}dB", "denoise": DENOISE, "resample": RESAMPLE}
    rows = []
    for name, treatment in variants.items():
        path = source if treatment is None else folder / f"{source.stem}-{name}.wav"
        elapsed = 0.
        if treatment is not None:
            elapsed = make(path, [*wav_input(source), "-af", treatment])
        altered = audio_info(path)
        verify_timing(original, altered, original["channels"])
        rows.append(evaluate_audio(case, path, model_filter,
                    dict(variant=name, treatment=treatment, media=altered,
                         peak_dbfs=peak(path), preprocess_wall_seconds=round(elapsed, 6)), detail=detail))
    if isolated:
        tracks, track_info = [], []
        elapsed = 0.
        for channel in range(2):
            track = folder / f"isolated-{channel}.wav"
            treatment = f"pan=mono|c0=c{channel}"
            elapsed += make(track, [*wav_input(source), "-af", treatment])
            measured = audio_info(track)
            verify_timing(original, measured, 1)
            track_info.append(dict(**measured, treatment=treatment))
            tracks.append(track)
        rows.append(evaluate_audio(case, source, model_filter, dict(variant="independent_channels",
                    tracks=track_info, preprocess_wall_seconds=round(elapsed, 6)), tracks, detail))
    if audio_info(source) != original:
        raise ValueError("immutable condition input changed")
    return dict(input=original, variants=rows)


def fixtures(source, folder, base):
    info = audio_info(source)
    if info["channels"] != 1:
        raise ValueError("the FLEURS seed must be mono")
    rate, frames = info["rate"], info["frames"]
    duration = info["seconds"]
    cases = [("clean_read_speech", source, base, None)]
    generated = [
        ("quiet", "-af", "volume=-24dB"),
        ("noisy", "-filter_complex",
         f"anoisesrc=r={rate}:a=0.085:d={duration}:c=pink:s=4506[n];"
         "[0:a][n]amix=inputs=2:duration=first:normalize=0"),
    ]
    lower = words(base["reference"])
    both = {**base, "kind": "known-synthetic-mix", "reference": f'{base["reference"]} {SECOND}',
            "spans": [*base["spans"], {"kind": "negation", "text": "do not", "start": len(lower),
                                       "end": len(lower)+2}]}
    voice = (f"flite=voice=slt:text={SECOND},aresample={rate},"
             f"adelay=2100,apad=whole_len={frames},atrim=end_sample={frames}[voice];")
    mix = "[0:a][voice]amix=inputs=2:duration=first:weights='0.75 0.65':normalize=0"
    generated += [
        ("overlap_mono", "-filter_complex", voice+mix),
        ("mixed_stereo", "-filter_complex", voice+
         "[0:a]asplit[main_a][main_b];[voice]asplit[voice_a][voice_b];"
         "[main_a][voice_a]amix=inputs=2:duration=first:weights='0.8 0.35':normalize=0[left];"
         "[main_b][voice_b]amix=inputs=2:duration=first:weights='0.6 0.75':normalize=0[right];"
         "[left][right]join=inputs=2:channel_layout=stereo:map=0.0-FL|1.0-FR"),
        ("isolated_stereo", "-filter_complex", voice+
         "[0:a][voice]join=inputs=2:channel_layout=stereo:map=0.0-FL|1.0-FR"),
    ]
    for name, flag, treatment in generated:
        path = folder / f"{name}.wav"
        make(path, [*wav_input(source), flag, treatment])
        verify_timing(info, audio_info(path), 2 if name.endswith("stereo") else 1)
        case = base if name in ("quiet", "noisy") else both
        cases.append((name, path, case, treatment))
    return cases


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("fleurs_wav", type=Path)
    parser.add_argument("--studio", type=Path, help="optionally read a frozen local studio PCM excerpt")
    parser.add_argument("--studio-reference", type=Path, help="JSON case with reference, spans and verification.audio_sha256")
    parser.add_argument("--detail", action="store_true", help="include hypothesis text in the private report")
    parser.add_argument("--model-dir", type=Path, default=Path("/usr/share/pocketsphinx/model/en-us"))
    args = parser.parse_args()
    if bool(args.studio) != bool(args.studio_reference):
        parser.error("provide both --studio and --studio-reference")
    if not re.fullmatch(r"[/A-Za-z0-9_.-]+", str(args.model_dir.resolve())):
        parser.error("unsupported model directory characters")
    model = args.model_dir.resolve()
    acoustic = model/"en-us"
    dictionary = model/"cmudict-en-us.dict"
    language = model/"en-us.lm.bin"
    asr = (f"apad=pad_dur=1,asr=hmm={acoustic}:dict={dictionary}:lm={language},"
           "ametadata=mode=print:key=lavfi.asr.text:file=-")
    report = {"schema":"preprocess-v1", "ffmpeg":subprocess.check_output(["ffmpeg", "-version"], text=True).splitlines()[0],
              "recognizer":{"name":"FFmpeg PocketSphinx","filter":asr,
                            "assets_sha256":{str(p.relative_to(model)):file_hash(p)
                                             for p in sorted([dictionary, language,
                                                              *(p for p in acoustic.iterdir() if p.is_file())])}},
              "conditions":{}}
    base = json.loads(FLEURS.read_text())["cases"][0]
    if audio_info(args.fleurs_wav)["sha256"] != base["verification"]["audio_sha256"]:
        parser.error("FLEURS source hash mismatch")
    with tempfile.TemporaryDirectory() as tmp:
        folder = Path(tmp)
        cases = fixtures(args.fleurs_wav, folder, base)
        if args.studio:
            case = json.loads(args.studio_reference.read_text())
            if audio_info(args.studio)["sha256"] != case["verification"]["audio_sha256"]:
                parser.error("studio source hash mismatch")
            cases.append(("clean_studio", args.studio, case, None))
            report["studio_reference_sha256"] = file_hash(args.studio_reference)
        report["timing_marker_offsets_seconds"] = {rate: verify_filter_timing(folder, rate)
                                                   for rate in sorted({audio_info(p)["rate"] for _,p,_,_ in cases})}
        for name, path, case, config in cases:
            destination = folder/name
            destination.mkdir()
            item = evaluate_condition(case, path, destination, asr, args.detail, name == "isolated_stereo")
            report["conditions"][name] = dict(fixture_filter=config, **item)
    if file_hash(args.fleurs_wav) != base["verification"]["audio_sha256"]:
        raise ValueError("FLEURS source changed")
    print(json.dumps(report, indent=2, sort_keys=True))


if __name__ == "__main__":
    main()
