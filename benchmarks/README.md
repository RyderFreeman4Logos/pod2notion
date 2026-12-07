# ASR fidelity benchmark

Run `python3 benchmarks/fidelity.py benchmarks/synthetic-v1.json > report.json`. The script reads local data and runs no ASR or text model. The synthetic dataset uses known omissions and substitutions to exercise the metrics. It includes a deliberately wrong numeric word with a fabricated logprob. A separate recorded-speech example uses a locally produced PocketSphinx hypothesis and an independently checked FLEURS reference.

For a recognition experiment, make a versioned copy of the manifest. Use short excerpts with speaker boundaries and critical spans marked independently by a human listening to the original audio. Set `kind` to `human-audio-verified` and record the reviewer, audio hash/interval, licensing and review method in `verification`. Set `kind` to `pairwise` for two unverified transcripts. Keep transcript pairs, annotations and audio you cannot redistribute outside the repo. Keep the dataset and references fixed across treatments. State the recognizer/version, effective parameters, source/variant hashes, duration, wall time, compute and billed amount in `run`. Capture candidate texts from authorized experiments separately before running this tool. The supplied cases bill USD 0.

The script uses Unicode NFKC and case folding, folds curly apostrophes, and ignores punctuation except internal apostrophes, decimal/group separators and the symbols listed in `WORD`. WER aligns normalized regex tokens, so scripts without word spaces should use CER; CER aligns normalized code points after joining tokens. Empty references have an undefined rate. Exact Levenshtein alignment reports insertion, deletion and substitution counts, with ties resolved diagonal, deletion, then insertion. Use aligned excerpts if either alignment exceeds 20 million cells. The exact-source comparison also reports case and punctuation differences, ignoring either whitespace runs or all whitespace. Optional `variation_tags` are human labels for style differences such as punctuation and fillers, with fillers retained in the metrics.

Each annotation identifies a half-open range of normalized reference words and repeats its reference text as a check. The report lists the alignment operations intersecting each range. Only insertions strictly inside a span count towards that span. Proposition, objection, attribution and other categories come from the annotations. Review those rows against the audio before interpreting them as verified errors. Keep low-confidence signals, critical errors and pairwise disagreements separate from WER and CER.

To check a compact export, add `--markdown PATH --segments PATH`. The audit checks contiguous locator IDs and resolves them to exact saved start/end values. It verifies source characters and token boundaries inside each segment after collapsing whitespace runs. Legacy segment boundaries can contain an optional separator because the source spacing at those positions is missing from the saved segments. Add `--asr-raw PATH` for each saved ASR response in source order to verify the segment text against the provider text. With the default compact view, also pass `--segment-text PATH` to verify exact native spacing and keep locators within source parts. Chapter ranges must begin and end on paragraph boundaries. Add `--notion PATH` to compare every reading block to the separately saved Notion readback `blocks.json`. The workflow test uses independent expected chapter ranges and catches a deliberate speech change. The report includes UTF-8 bytes and Unicode character counts. If `tiktoken` and its encoding data are already installed locally, add `--tokenizer ENCODING` to count actual tokens for that encoding. Compare the same episode and encoding across candidate reports. Context size alone does not measure downstream reasoning quality.

Run `python3 benchmarks/fidelity.py benchmarks/fleurs-en-us-v1.json` to replay the recorded-speech baseline metrics. The manifest pins a CC BY 4.0 excerpt from Google FLEURS (Conneau et al.), including the exact audio hash and recognition settings. The dataset's independent listeners checked that the source recordings matched the transcripts. [Frozen dataset directory](https://huggingface.co/datasets/google/fleurs/tree/70bb2e84b976b7e960aa89f1c648e09c59f894dd/data/en_us) · [Collection and validation, section 2.1](https://arxiv.org/abs/2205.12446) · [CC BY 4.0](https://creativecommons.org/licenses/by/4.0/)

For local reproduction, extract the WAV named by the manifest from `data/en_us/audio/test.tar.gz` at the pinned revision. Check its SHA-256 before recognition. The Debian model paths in this invocation correspond to the recorded PocketSphinx configuration.

```sh
ffmpeg -v error -protocol_whitelist file -i 1003119935936341070.wav \
  -af 'apad=pad_dur=1,asr=hmm=/usr/share/pocketsphinx/model/en-us/en-us:dict=/usr/share/pocketsphinx/model/en-us/cmudict-en-us.dict:lm=/usr/share/pocketsphinx/model/en-us/en-us.lm.bin,ametadata=mode=print:key=lavfi.asr.text:file=-' \
  -f null -
```

## Native Scribe confidence on Lex #506

Run `python3 benchmarks/lex506_confidence.py publisher.html asr.raw.json` with the downloaded publisher reference and the cached Scribe v3 response for YouTube ID `69lmLakvDdE`. [Human-generated publisher reference](https://lexfridman.com/daniel-kokotajlo-transcript/)

The receipt pins the inputs and the five non-overlapping excerpts. Each excerpt starts and ends on a unique eight-token anchor within 12 seconds of a publisher timestamp. The script aligns normalized words, groups insertions and substitutions by provider word index, and counts deletions separately because absent words have no logprob. Thresholds flag a word when its logprob is strictly below the cutoff. The calibration and holdout excerpts use about 16.5 and 23.4 minutes of the episode, respectively.

| Cutoff | Calibration precision / recall | Holdout precision / recall |
| --- | --- | --- |
| −0.1 | 19.5% / 15.5% | 24.0% / 14.1% |
| −0.2 | 28.2% / 11.3% | 27.0% / 9.4% |
| −0.4 (default) | 41.2% / 7.2% | 28.6% / 4.7% |
| −0.7 | 50.0% / 2.1% | 66.7% / 0.9% |
| −1.0 | 100% / 1.0% | 100% / 0.5% |

At −0.4, the holdout yielded 10 true positives, 25 false positives, and 203 false negatives against the publisher text, plus 19 deleted tokens outside the confidence denominator. The reference can differ in filler, number formatting, and editorial wording. Six eight-second clips were also checked with local CPU Whisper base.en INT8 at model revision `3d3d5dee26484f91867d81cb899cfcf72b96be6c`. In the clip containing 298.46 seconds, the local recognizer agreed with the publisher numeral boundary, while Scribe joined the phase number and identifier. Scribe assigned the word a logprob of −0.139, above the default cutoff. Another apparent numeral discrepancy at 7453.43 seconds was attributable to number formatting. The checks cost USD 0 and establish neither a global error probability nor multi-episode accuracy. Use the confidence flags and lexical reasons as candidates for review or selective second-pass ASR (issue #38). [Pinned model](https://huggingface.co/Systran/faster-whisper-base.en/tree/3d3d5dee26484f91867d81cb899cfcf72b96be6c)


## Selective second-pass ASR on Lex #506

The [experiment receipt](lex506-second-pass-v1.json) records source and response hashes, exact windows, recognition settings, and the publisher spot checks. Run the README local-adapter example on a copy of the Lex #506 episode cache with the pinned model and Python environment from the receipt. Apply the default preview, then repeat with `--segment S00066 --segment S01923 --only-segments`. Use [whisper_window.py](whisper_window.py) as the local adapter. It decodes the selected FLAC to the mono 16 kHz samples that Whisper expects, disables its VAD, and returns local word timestamps. The source was the original cached Opus. [Publisher reference](https://lexfridman.com/daniel-kokotajlo-transcript/)

The default selected 6 windows totaling 36.04 seconds (0.273% of a 13,201-second episode). That would be about USD 0.0020 at the example single-channel Scribe base rate, compared with USD 0.7334 for a full pass. The manual selection used 19.66 seconds. Both local passes cost USD 0.

- At 298.46 seconds, the high-confidence Scribe result merged the phase number with the following identifier. The default budget missed it. The explicitly selected window let the local model separate the phase and identifier, agreeing with the publisher reference.
- At about 358 seconds, the automated window exposed a term disagreement. Both recognizers differed from the publisher. Rechecking the same clip produced evidence for review.
- At 7453.43 seconds, the apparent discrepancy was a percent-spacing difference. Both readings gave the same numeric value after normalization.

These three targeted checks include one correctly recovered identifier on explicit selection and one automatically surfaced term discrepancy with no verified correction. The results do not estimate episode-wide sensitivity or justify changing the canonical transcript.

## Optional preprocessing experiment

Run `python3 benchmarks/preprocess.py 1003119935936341070.wav > report.json`. This uses the frozen FLEURS clip above, generates a fixed quiet fixture, seeded pink noise, and overlapping audio with a libflite voice. The stereo fixtures deliberately differ. Both speakers are present on each track of the mixed fixture. Each track has only one speaker in the isolated fixture. Recognition by track runs only on the isolated fixture. All mixed hypotheses are scored against the two reference utterances in fixed speaker order, so the score can penalize a different ordering. The recognizer is local FFmpeg PocketSphinx.

The [experiment receipt](preprocess-v1.json) includes the exact treatment filters, source and derivative SHA-256 values, channel counts and durations, wall times, WER, CER, omissions, and critical-span edit counts. Gain is capped at 6 dB with at least 1 dB of headroom. The denoise variant pads and compensates for a 25 ms filter delay. Two markers at both tested input sample rates verified offsets within one output sample. The resample alternative uses 22.05 kHz and keeps the input channel layout. Each treatment starts from the same condition input. The baseline reads that input as-is. The recognizer does its own internal resampling and channel selection.

| Input | Untouched WER | Bounded gain | Denoise | Resample | Per isolated track |
| --- | ---: | ---: | ---: | ---: | ---: |
| Clean FLEURS reader | 58% | 47% | 63% | 58% | — |
| Clean Lex #506 studio | 13% | 13% | 26% | 13% | — |
| Quiet | 95% | 74% | 100% | 74% | — |
| Seeded noise | 100% | 100% | 100% | 100% | — |
| Overlap in mono | 93% | 93% | 97% | 97% | — |
| Mixed stereo | 93% | 90% | 93% | 93% | — |
| Isolated stereo | 97% | 93% | 97% | 97% | 53% |

On quiet audio, denoising raised deletions from 3 to 18. Gain and resampling helped the short quiet fixture, and independently recognizing isolated channels helped the constructed stereo recording. The severe seeded noise remained difficult. The clean studio check confirmed degradation with denoise even though the critical-span count alone fell. All runs spent USD 0. These are small PocketSphinx comparisons, with digit versus word formatting included in lexical WER. Keep preprocessing opt-in pending broader audio and recognizer-specific evidence.

For the optional studio row, extract exactly 45.20–52.32 seconds from cached Lex #506 Opus with restricted file-only FFmpeg input and convert to stereo PCM WAV at the source sample rate. Use `-ss 45.20 -t 7.12` with `-c:a pcm_s16le -flags:a +bitexact -fflags +bitexact`. Match the studio SHA-256 in the receipt. Supply `--studio WAV --studio-reference JSON` with the matching two sentences from the first publisher turn (23 normalized words), the critical spans `[5,8)` and `[16,23)`, and the WAV hash in `verification.audio_sha256`. Keep licensed source audio and reference text in the local experiment directory. [Publisher reference](https://lexfridman.com/daniel-kokotajlo-transcript/)

## Contextual glossary preview on Lex #506

Two offline previews on the exact original cache produced equal shortlists without creating an ASR revision. A seven-entry glossary included the guest name, AI Futures Project, AI 2027, superintelligence, and three distractors: Transformer, neural codec, and interstellar dust. Only the four locally matched terms entered through the glossary. Link fragments seen in the earlier preview were removed before the final shortlist. At the example Scribe rate, the whole-episode preview was USD 0.7334 without terms and USD 0.8801 with terms. Actual spend was zero. This measures candidate selection and estimated cost. The paired ASR test for recognition gains and false insertions remains open in #35.

### Pre-ASR silence policy

Run `python benchmarks/vad.py AUTHORIZED_FIXTURE_DIR SILERO_ONNX` with NumPy,
ONNX Runtime, and FFmpeg. The directory must contain three authorized
`references/ref-{1,2,3}.wav` inputs. The December 6 synthetic comparison used
Silero v6.2 (SHA-256
`1a153a22f4509e292a94e67d6f9b85e8deb25b4988682b7e174c65279d8788e3`)
and ONNX Runtime 1.23.2. The script compares cuts on a common 32 ms grid.
A miss is the duration of nonzero samples from known inserted speech that
would be removed, including short acknowledgements and stereo cancellation.

| Policy | Clean audio removed | Quiet speech missed | Anti-phase speech missed |
| --- | ---: | ---: | ---: |
| Silero mono at 0.50 | 15.704 s | 4.798 s | 4.798 s |
| Silero per channel at 0.10 | 10.640 s | 4.798 s | 0 s |
| Silero per channel at 0.10 plus −80 dBFS peak guard | 10.160 s | 4.798 s | 0 s |
| Exact zero in every channel | 10.160 s | 0 s | 0 s |

The exact-zero policy also missed zero labeled speech in the noisy overlap and
short-acknowledgement fixtures. It removed no audio from the noisy fixture.
Production measures native samples and keeps all-silent or unreadable evidence.
The comparison is limited to these placements and levels. A separate
coordinator benchmark found that Silero v6.3 with a −52 dBFS guard could
remove an entire 0.48 s synthetic acknowledgement or a 10.976 s quiet,
noisy public reference. Its −75 dBFS guard retained the tested inserts.

On the synthetic fixture above, a separate run used Silero v6.3
(SHA-256 `f6f4407b41e05e277e7f5cfd9b9ae957b1dfe763c6076a934734c0b448e09b31`)
with per-channel probability below 0.05, a −75 dBFS peak guard, a 9-second
minimum window and 1.75-second pads. It removed 4.798375 seconds of labeled
speech at a gain of 0.00003 in one channel. With the production 8-second
minimum and 1.5-second pads, the exact-zero policy kept all labeled
speech and removed 35.184 seconds of digital silence.
These results describe the fixtures and gains tested.

An exact interval map preserves positions. Converting floating-point
decoded audio to FLAC can still change sample values. The local round-trip
test verifies this with a quiet tone next to digital silence. For a file
that can already be submitted as one part, optional VAD keeps its original
bytes when FLAC cannot preserve the decoded precision. Preview then reports
zero removed seconds and zero savings. Input that requires splitting or
container conversion still follows the existing FLAC path. The provider's
format list specifies WAV and FLAC containers. IEEE floating-point WAV
acceptance is unverified. [ElevenLabs input formats](https://elevenlabs.io/docs/overview/capabilities/speech-to-text#which-audio-and-video-formats-are-supported-in-the-api)
