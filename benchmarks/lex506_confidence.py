"""Compare timestamp-anchored publisher human transcript windows to cached Scribe scores."""
from bisect import bisect_left
from collections import Counter
from pathlib import Path
import argparse
from html.parser import HTMLParser
import hashlib
import json
import math
import re

from fidelity import align, words


class PublisherTranscript(HTMLParser):
    def __init__(self):
        super().__init__()
        self.depth = 0
        self.field = None
        self.text = []
        self.stamp = None
        self.turns = []

    def handle_starttag(self, tag, attrs):
        if tag == "span":
            self.depth += 1
            kind = dict(attrs).get("class")
            if kind in ("ts-timestamp", "ts-text"):
                self.field = kind, self.depth
                self.text.clear()

    def handle_data(self, data):
        if self.field:
            self.text.append(data)

    def handle_endtag(self, tag):
        if tag != "span":
            return
        if self.field and self.field[1] == self.depth:
            text = "".join(self.text).strip()
            if self.field[0] == "ts-timestamp":
                h, m, s = map(int, re.fullmatch(r"\((\d+):(\d\d):(\d\d)\)", text).groups())
                self.stamp = 3600*h + 60*m + s
            else:
                self.turns.append((self.stamp, text))
            self.field = None
        self.depth -= 1


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("publisher_html", type=Path)
    parser.add_argument("asr_raw", type=Path)
    args = parser.parse_args()
    publisher = PublisherTranscript()
    publisher.feed(args.publisher_html.read_text())
    if not publisher.turns or publisher.turns[0][0] != 0:
        parser.error("expected the complete Lex #506 publisher reference")
    timestamps, turns = zip(*publisher.turns)
    if list(timestamps) != sorted(timestamps):
        parser.error("publisher timestamps are out of order")
    raw = json.loads(args.asr_raw.read_text())["words"]
    tokens = [(token, i, w["start"], w["logprob"]) for i, w in enumerate(raw)
              if w["type"] == "word" for token in words(w["text"])]
    labels, ids, times, scores = zip(*tokens)

    def anchor(stamp):
        first = bisect_left(timestamps, stamp)
        for boundary in range(first, len(turns) - 1):
            text = " ".join(turns[boundary:boundary + 5])
            prefix = tuple(words(text)[:8])
            when = timestamps[boundary]
            if when > stamp + 120:
                raise ValueError(f"no unique eight-token anchor within 120 seconds of {stamp}")
            match = [i for i in range(bisect_left(times, when - 12), bisect_left(times, when + 12))
                     if labels[i:i + len(prefix)] == prefix]
            if len(prefix) == 8 and len(match) == 1:
                return boundary, match[0], round(times[match[0]], 2)
        raise ValueError(f"no anchor for {stamp}")

    receipt = {"schema": "lex506-confidence-v1", "publisher": "https://lexfridman.com/daniel-kokotajlo-transcript/",
               "hashes": {p.name: hashlib.sha256(p.read_bytes()).hexdigest()
                          for p in (args.publisher_html, args.asr_raw)}, "samples": []}
    thresholds = [-0.1, -0.2, -0.4, -0.7, -1.0]
    receipt["reference_turns_sha256"] = hashlib.sha256(
        json.dumps(publisher.turns, ensure_ascii=False).encode()
    ).hexdigest()
    total = {part: Counter() for part in ("calibration", "holdout")}
    for group, nominal_start, nominal_end in [
        ("calibration", 0, 480), ("calibration", 1800, 2280),
        ("holdout", 3600, 4080), ("holdout", 7200, 7680), ("holdout", 10800, 11280)
    ]:
        a, j, start = anchor(nominal_start)
        b, k, end = anchor(nominal_end)
        reference = words(" ".join(turns[a:b]))
        operations = align(reference, labels[j:k])
        candidate_ids = {i: p for i, p in zip(ids[j:k], scores[j:k])
                         if isinstance(p, (int, float)) and math.isfinite(p) and p <= 0}
        grouped_errors = {ids[j+y] for op, x, y in operations if op in ("insertion", "substitution")}
        counts = Counter(op for op, _, _ in operations)
        counts.update(scored=len(candidate_ids), scored_errors=len(grouped_errors & candidate_ids.keys()),
                      reference_tokens=len(reference), candidate_tokens=k-j)
        for cutoff in thresholds:
            flagged = {i for i, p in candidate_ids.items() if p < cutoff}
            counts.update({f"flag_{cutoff}": len(flagged), f"tp_{cutoff}": len(flagged & grouped_errors)})
        total[group].update(counts)
        receipt["samples"].append(dict(group=group, publisher_span=[timestamps[a], timestamps[b]],
                                      source_span=[start, end], counts=counts))

    for group, c in total.items():
        receipt[group] = {"counts": c, "thresholds": {}}
        for t in thresholds:
            tp, flagged, err = c[f"tp_{t}"], c[f"flag_{t}"], c["scored_errors"]
            receipt[group]["thresholds"][str(t)] = dict(
                tp=tp, fp=flagged-tp, fn=err-tp,
                precision=tp/flagged if flagged else None, recall=tp/err if err else None)
    print(json.dumps(receipt, indent=2, sort_keys=True))


if __name__ == "__main__":
    main()
