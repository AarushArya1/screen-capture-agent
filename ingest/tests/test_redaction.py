"""Presidio backstop: planted synthetic sensitive strings must not be stored."""

import json

import sqlalchemy as sa

from orcapo_ingest import db

from conftest import batch, event, post_batch

PLANTED = {
    "email": "jordan.example@example.org",
    "phone": "+1 (415) 555-0134",
    "card": "4111 1111 1111 1111",
    "person": "Maria Gonzalez",
}


def test_planted_strings_never_reach_the_store(api, client, engine):
    dev = api.enroll()
    evs = [
        event(dev, data={"app": "Synthetic Mail", "title": f"Inbox - {PLANTED['email']}"}),
        event(dev, data={"app": "Synthetic Phone", "title": f"Call {PLANTED['phone']}"}),
        event(dev, data={"app": "Synthetic Shop", "title": f"Card {PLANTED['card']} saved"}),
        event(dev, data={"app": "Synthetic Chat", "title": f"Chat with {PLANTED['person']}"}),
        event(
            dev,
            "web",
            data={
                "url": f"https://mail.example.com/u/{PLANTED['email']}/inbox",
                "title": f"{PLANTED['person']} - Synthetic Mail",
                "incognito": False,
                "audible": False,
                "tabCount": 1,
                "browser": "chrome",
            },
        ),
    ]
    r = post_batch(client, dev, batch(dev, evs))
    assert r.status_code == 200, r.text
    red = r.json()["redactions"]
    assert red.get("EMAIL_ADDRESS", 0) >= 2 and red.get("PERSON", 0) >= 2

    with engine.connect() as conn:
        dump = json.dumps([dict(r._mapping) for r in conn.execute(sa.select(db.events.c.data))])
        counts = json.dumps([r.redaction_counts for r in conn.execute(sa.select(db.batches))])
    for name, value in PLANTED.items():
        assert value not in dump, f"{name} leaked into the event store"
        assert value not in counts
    assert "<EMAIL_ADDRESS>" in dump and "<PERSON>" in dump
    # The URL host survives for analysis; only the path is scrubbed.
    assert "https://mail.example.com/u/<EMAIL_ADDRESS>/inbox" in dump


def test_url_credentials_are_dropped(scrubber):
    from orcapo_ingest.redact import scrub_url

    out, _ = scrub_url("https://synthetic:pa55@example.com:8443/a?q=1#f", scrubber)
    assert out == "https://example.com:8443/a?q=1#f"


def test_ordinary_titles_are_unchanged(api, client, engine):
    dev = api.enroll()
    titles = [
        "SQL self-join query",
        "Quarterly budget.xlsx",
        "main.rs - orcapo-agent",
        "Pull requests · synthetic-org/synthetic-repo",
        "Q3 planning - Google Docs",
        "Inbox (3)",
    ]
    evs = [event(dev, data={"app": "Synthetic App", "title": t}) for t in titles]
    r = post_batch(client, dev, batch(dev, evs))
    assert r.json()["redactions"] == {}
    with engine.connect() as conn:
        got = [row.data["title"] for row in conn.execute(sa.select(db.events).order_by(db.events.c.id))]
    assert got == titles
