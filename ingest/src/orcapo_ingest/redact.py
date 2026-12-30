"""Second-pass redaction with Microsoft Presidio (§5, §8.1).

The agent's on-device redactor is the main defense; this is the backstop.
Detected spans are replaced with `<ENTITY_TYPE>`. Only counts are returned,
never the matched values.
"""

from __future__ import annotations

from collections import Counter
from typing import Protocol
from urllib.parse import urlsplit, urlunsplit

# Fields scanned per source. App names and booleans are left alone.
SCANNED_FIELDS = {"window": ("title",), "web": ("title", "url"), "afk": (), "pause": ()}


class Scrubber(Protocol):
    def scrub(self, text: str) -> tuple[str, Counter[str]]: ...


class PresidioScrubber:
    def __init__(self, entities: tuple[str, ...], min_score: float, model: str) -> None:
        from presidio_analyzer import AnalyzerEngine
        from presidio_analyzer.nlp_engine import NlpEngineProvider

        nlp = NlpEngineProvider(
            nlp_configuration={
                "nlp_engine_name": "spacy",
                "models": [{"lang_code": "en", "model_name": model}],
                # spaCy labels with no Presidio entity; ignore instead of warning.
                "ner_model_configuration": {
                    "labels_to_ignore": [
                        "CARDINAL", "ORDINAL", "QUANTITY", "MONEY", "PERCENT",
                        "WORK_OF_ART", "LAW", "LANGUAGE", "PRODUCT", "EVENT", "FAC",
                    ]
                },
            }
        ).create_engine()
        self._analyzer = AnalyzerEngine(nlp_engine=nlp, supported_languages=["en"])
        self._entities = list(entities)
        self._min_score = min_score
        # Warm up so the first request is not slow.
        self._analyzer.analyze(text="warm up", language="en", entities=self._entities)

    def scrub(self, text: str) -> tuple[str, Counter[str]]:
        counts: Counter[str] = Counter()
        if not text.strip():
            return text, counts
        results = self._analyzer.analyze(
            text=text,
            language="en",
            entities=self._entities,
            score_threshold=self._min_score,
        )
        spans = _non_overlapping(results)
        out = text
        for r in sorted(spans, key=lambda r: r.start, reverse=True):
            out = out[: r.start] + f"<{r.entity_type}>" + out[r.end :]
            counts[r.entity_type] += 1
        return out, counts


def _non_overlapping(results: list) -> list:
    """Keep the highest-scoring, then longest, span where spans overlap."""
    kept: list = []
    for r in sorted(results, key=lambda r: (-r.score, -(r.end - r.start))):
        if all(r.end <= k.start or r.start >= k.end for k in kept):
            kept.append(r)
    return kept


def scrub_event_data(source: str, data: dict, scrubber: Scrubber) -> tuple[dict, Counter[str]]:
    counts: Counter[str] = Counter()
    out = dict(data)
    for field in SCANNED_FIELDS.get(source, ()):
        value = out.get(field)
        if not isinstance(value, str):
            continue
        out[field], c = scrub_url(value, scrubber) if field == "url" else scrubber.scrub(value)
        counts.update(c)
    return out, counts


def scrub_url(url: str, scrubber: Scrubber) -> tuple[str, Counter[str]]:
    """Keep scheme and host (needed for analysis, §11); scrub path, query and
    fragment. A URL that does not parse is scrubbed whole."""
    try:
        parts = urlsplit(url)
    except ValueError:
        return scrubber.scrub(url)
    if not parts.scheme or not parts.netloc:
        return scrubber.scrub(url)
    counts: Counter[str] = Counter()

    def each(text: str, seps: str) -> str:
        # Scrub piece by piece: Presidio's email pattern also matches "/", so
        # on a whole path it over-matches and then rejects the match.
        if not seps:
            new, c = scrubber.scrub(text)
            counts.update(c)
            return new
        return seps[0].join(each(p, seps[1:]) for p in text.split(seps[0]))

    scrubbed = [each(parts.path, "/"), each(parts.query, "&="), each(parts.fragment, "/&=")]
    # Credentials in the authority part are never kept.
    host = parts.hostname or ""
    netloc = host + (f":{parts.port}" if parts.port else "")
    return urlunsplit((parts.scheme, netloc, *scrubbed)), counts
