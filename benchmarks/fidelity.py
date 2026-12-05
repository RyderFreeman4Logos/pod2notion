#!/usr/bin/env python3
"""Compare local transcripts and exports without running any recognizer."""

import argparse
import json
import math
import re
import sys
import unicodedata
from collections import Counter
from pathlib import Path

WORD = re.compile(r"[^\W_]+(?:['’][^\W_]+|(?<=\d)[.,](?=\d)\d+)*|[%°−]", re.UNICODE)
RANGE = r"S(\d{5,})(?:–S(\d{5,}))?"
TIME = r"\d{2,}:\d{2}:\d{2}"
ESCAPE = re.compile(r"\\([\\`*_{}\[\]<>#!|~])")
KINDS = {
    "name", "term", "number", "unit", "negation", "quantifier", "conditional",
    "interruption", "clause", "proposition", "objection", "attribution",
}


def words(text):
    return WORD.findall(unicodedata.normalize("NFKC", text).casefold().replace("’", "'"))


def align(reference, candidate):
    """Exact Levenshtein; ties prefer diagonal, deletion, insertion in that order."""
    if reference == candidate:
        return [("match", i, i) for i in range(len(reference))]
    width = len(candidate) + 1
    height = len(reference) + 1
    if width * height > 20_000_000:
        raise ValueError("alignment exceeds 20 million cells; use shorter aligned excerpts")
    trace = bytearray(width * height)
    previous = list(range(width))
    for i, left in enumerate(reference, 1):
        row = [i]
        for j, right in enumerate(candidate, 1):
            diagonal = previous[j - 1] + (left != right)
            deletion = previous[j] + 1
            insertion = row[-1] + 1
            best = min(diagonal, deletion, insertion)
            trace[i * width + j] = 0 if best == diagonal else 1 if best == deletion else 2
            row.append(best)
        previous = row
    i, j = height - 1, width - 1
    operations = []
    while i or j:
        direction = trace[i * width + j]
        if i and j and direction == 0:
            i -= 1
            j -= 1
            op = "match" if reference[i] == candidate[j] else "substitution"
        elif i and (not j or direction == 1):
            i -= 1
            op = "deletion"
        else:
            j -= 1
            op = "insertion"
        operations.append((op, i, j))
    return operations[::-1]


def metrics(operations, length):
    counts = Counter(op for op, _, _ in operations)
    result = {key: counts[key] for key in ("insertion", "deletion", "substitution")}
    result["reference_units"] = length
    result["error_rate"] = (sum(counts.values()) - counts["match"]) / length if length else None
    return result


def evaluate(case):
    reference = words(case["reference"])
    candidate = words(case["candidate"])
    operations = align(reference, candidate)
    scores = {index: score for index, score in case.get("candidate_logprobs", ())}
    if any(not 0 <= index < len(candidate) or not math.isfinite(score) or score > 0
           for index, score in scores.items()):
        raise ValueError(f"invalid candidate logprob in {case['id']}")
    spans = []
    for span in case.get("spans", []):
        start, end = span["start"], span["end"]
        if not 0 <= start < end <= len(reference) or span["kind"] not in KINDS:
            raise ValueError(f"invalid annotated span in {case['id']}: {span}")
        if reference[start:end] != words(span["text"]):
            raise ValueError(f"annotated text disagrees with reference in {case['id']}: {span}")
        errors = [
            {"operation": op, "reference_index": i, "candidate_index": j}
            for op, i, j in operations
            if (op in {"substitution", "deletion"} and start <= i < end)
            or (op == "insertion" and start < i < end)
        ]
        for error in errors:
            if error["operation"] != "deletion" and (index := error["candidate_index"]) in scores:
                error["candidate_logprob"] = scores[index]
        spans.append({**span, "errors": errors})
    ref_chars, hyp_chars = "".join(reference), "".join(candidate)
    retention = {}
    for separator in (" ", ""):
        # No lexical normalization here: count loss of punctuation, case and source characters.
        left = separator.join(case["reference"].split())
        right = separator.join(case["candidate"].split())
        retention["exact_collapsed_whitespace" if separator else "exact_without_whitespace"] = left == right
    return {
        "id": case["id"],
        "kind": case["kind"],
        "word": metrics(operations, len(reference)),
        "character": metrics(align(ref_chars, hyp_chars), len(ref_chars)),
        "critical_spans": spans,
        "source_character_checks": retention,
        "variation_tags": case.get("variation_tags", []),
        "run": case.get("run"),
        "verification": case.get("verification"),
    }


def matches_source(text, segments):
    """Normalize whitespace runs; allow a separator only at an old segment boundary."""
    text = " ".join(text.split())
    offset = 0
    for segment in segments:
        chunk = " ".join(segment["text"].split())
        if not chunk:
            continue
        if offset and text.startswith(" ", offset):
            offset += 1
        if not text.startswith(chunk, offset):
            return False
        offset += len(chunk)
    return offset == len(text)


def locator_audit(markdown, segments, notion=None, tokenizer=None, raw_parts=(), segment_text=None):
    """Independent compact export check over saved Markdown, segments and optional readback."""
    header, heading, body = markdown.partition("\n## Full transcript\n\n")
    if not heading:
        raise ValueError("missing Full transcript heading")
    blocks = body.strip("\n").split("\n\n")
    marker = blocks.pop()
    if not marker.startswith("END OF TRANSCRIPT | ") or len(blocks) % 2:
        raise ValueError("missing completeness marker or malformed transcript")
    if [s["id"] for s in segments] != list(range(1, len(segments) + 1)):
        raise ValueError("source segment IDs are not contiguous")
    if segment_text is not None:
        if segment_text["schema"] != "segment-text-v1" or len(segment_text["segment_spans"]) != len(segments):
            raise ValueError("invalid segment text sidecar")
        spans = segment_text["segment_spans"]
        parts = [text.encode("utf-8") for text in segment_text["parts"]]
        if raw_parts and parts != ["".join(w["text"] for w in p["words"]).encode("utf-8") for p in raw_parts]:
            raise ValueError("segment text sidecar differs from native words")
    next_id = 1
    rows = []
    for index in range(0, len(blocks), 2):
        locator = ESCAPE.sub(r"\1", blocks[index])
        match = re.fullmatch(rf"\*\*(?:({TIME}) \| )?{RANGE}\*\*", locator)
        if not match:
            raise ValueError(f"invalid compact locator: {locator}")
        timestamp, first, last = match.groups()
        first, last = int(first), int(last or first)
        if first != next_id or not first <= last <= len(segments):
            raise ValueError(f"noncontiguous compact locator: {locator}")
        source = segments[first - 1:last]
        start = source[0]["start"]
        end = max(s["end"] for s in source)
        if any(seg["speaker"] != source[0]["speaker"] for seg in source):
            raise ValueError(f"locator crosses a source speaker boundary: {locator}")
        if timestamp and sum(int(p) * 60**i for i, p in enumerate(reversed(timestamp.split(":")))) != math.floor(start * 1000 + 0.5) // 1000:
            raise ValueError(f"locator time disagrees with source: {locator}")
        text = ESCAPE.sub(r"\1", blocks[index + 1])
        if not matches_source(text, source):
            raise ValueError(f"locator speech differs from source: {locator}")
        if segment_text is not None:
            a, b = spans[first - 1], spans[last - 1]
            if a["part"] != b["part"]:
                raise ValueError(f"locator crosses a source part boundary: {locator}")
            expected = parts[a["part"]][a["start_byte"]:b["end_byte"]].decode("utf-8")
            expected = expected.strip().replace("\r\n", " ").replace("\r", " ").replace("\n", " ")
            if text != expected:
                raise ValueError(f"locator spacing differs from source: {locator}")
        rows.append({"first": first, "last": last, "start": start, "end": end, "plain": f"{locator[2:-2]}\n{text}"})
        next_id = last + 1
    if next_id != len(segments) + 1:
        raise ValueError("locators do not cover all segments")
    if raw_parts and not matches_source(" ".join(part["text"] for part in raw_parts), segments):
        raise ValueError("segments differ from saved ASR characters")
    chapters = []
    _, chapter_heading, chapter_body = header.partition("\n## Chapters\n\n")
    if chapter_heading:
        for line in chapter_body.strip("\n").split("\n"):
            if not line.startswith("- "):
                raise ValueError(f"invalid chapter: {line}")
            line = ESCAPE.sub(r"\1", line[2:])
            match = re.search(rf" \({RANGE}\)$", line)
            first = last = None
            if match:
                first, last = int(match[1]), int(match[2] or match[1])
                line = line[:match.start()]
                starts, ends = {r["first"] for r in rows}, {r["last"] for r in rows}
                if first not in starts or last not in ends or first > last:
                    raise ValueError("chapter boundary splits a compact paragraph")
            chapters.append({"label": line, "first": first, "last": last})
    if notion is not None:
        plain = [
            "".join(run["plain_text"] for run in block[block["type"]]["rich_text"])
            for block in notion
        ]
        # Compare all reading blocks including chapter text, ignoring API block packing.
        expected = [
            ESCAPE.sub(r"\1", block.replace("  \n", "\n"))
            for block in header.rstrip("\n").split("\n\n")[1:]
        ]
        expected = [s.removeprefix("## ") for s in expected]
        expected.extend(["Full transcript", *(row["plain"] for row in rows), ESCAPE.sub(r"\1", marker)])
        if "\n".join(plain) != "\n".join(expected).rstrip("\n"):
            raise ValueError("Notion readback differs from Markdown")
    return {
        "bytes": len(markdown.encode("utf-8")),
        "characters": len(markdown),
        "tokenizer": tokenizer.name if tokenizer else None,
        "tokens": len(tokenizer.encode_ordinary(markdown)) if tokenizer else None,
        "readback_checked": notion is not None,
        "raw_parts_checked": len(raw_parts),
        "native_spacing_checked": segment_text is not None,
        "chapters": chapters,
        "locators": [{k: v for k, v in row.items() if k != "plain"} for row in rows],
    }


def summarize(report):
    print(f"Dataset {report['dataset']} ({report['version']})", file=sys.stderr)
    for case in report["cases"]:
        label = "disagreement" if case["kind"] == "pairwise" else "error rate"
        print(f"{case['id']} [{case['kind']}] word {label} {case['word']['error_rate']}, "
              f"character {label} {case['character']['error_rate']}", file=sys.stderr)
        for span in case["critical_spans"]:
            print(f"  {span['kind']} {span['text']!r}: {len(span['errors'])} edit(s)", file=sys.stderr)
    if export := report.get("export"):
        print(f"Export: {export['bytes']} UTF-8 bytes, {len(export['locators'])} locators, "
              f"Notion readback verified: {export['readback_checked']}", file=sys.stderr)


def local_tokenizer(name):
    from unittest.mock import patch

    import tiktoken

    def local_read(path):
        if "://" in path:
            raise ValueError("tokenizer data is not cached locally")
        return Path(path).read_bytes()

    with patch("tiktoken.load.read_file", side_effect=local_read):
        return tiktoken.get_encoding(name)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("manifest", type=Path)
    parser.add_argument("--markdown", type=Path)
    parser.add_argument("--segments", type=Path)
    parser.add_argument("--notion", type=Path)
    parser.add_argument("--asr-raw", type=Path, action="append", default=[], help="raw response in source part order")
    parser.add_argument("--segment-text", type=Path, help="segment-text.json for the default compact view")
    parser.add_argument("--tokenizer", help="optional local tiktoken encoding with pre-cached data")
    args = parser.parse_args()
    try:
        manifest = json.loads(args.manifest.read_text(encoding="utf-8"))
        if manifest["schema"] != 1:
            raise ValueError("unsupported benchmark manifest schema")
        cases = manifest["cases"]
        for case in cases:
            if case["kind"] not in {"synthetic", "human-audio-verified", "pairwise"}:
                raise ValueError(f"invalid evidence kind: {case['kind']}")
            if case["kind"] == "human-audio-verified" and not case.get("verification"):
                raise ValueError("human-audio-verified cases require verification provenance")
        report = {k: manifest[k] for k in ("schema", "dataset", "version", "limitations")}
        report["cases"] = [evaluate(case) for case in cases]
        if args.markdown or args.segments or args.notion or args.tokenizer or args.asr_raw or args.segment_text:
            if not args.markdown or not args.segments:
                raise ValueError("export audit needs both --markdown and --segments")
            tokenizer = local_tokenizer(args.tokenizer) if args.tokenizer else None
            report["export"] = locator_audit(
                args.markdown.read_text(encoding="utf-8"),
                json.loads(args.segments.read_text(encoding="utf-8")),
                json.loads(args.notion.read_text(encoding="utf-8")) if args.notion else None,
                tokenizer,
                [json.loads(part.read_text(encoding="utf-8")) for part in args.asr_raw],
                json.loads(args.segment_text.read_text(encoding="utf-8")) if args.segment_text else None,
            )
        summarize(report)
        print(json.dumps(report, ensure_ascii=False, indent=2))
    except (OSError, ValueError, KeyError, TypeError, ImportError) as error:
        parser.exit(1, f"benchmark: {error}\n")


if __name__ == "__main__":
    main()
