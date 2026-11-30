"""Tests for the edition composer. Run from anywhere:

python3 daily-news/scripts/test_compose_edition.py
"""

from __future__ import annotations

import importlib.util
import json
import tempfile
import unittest
from pathlib import Path


def load_module():
    path = Path(__file__).with_name("compose_edition.py")
    spec = importlib.util.spec_from_file_location("compose_edition", path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


compose_edition = load_module()


def base_edition():
    return {
        "masthead": "Daily News",
        "published": "2026-11-28T08:00:00-05:00",
        "lead": {
            "kicker": "City desk",
            "headline": "A quiet morning",
            "deck": "Nothing filed yet, so the deck stays exactly as the desk wrote it.",
            "byline": "The project desk",
            "paragraphs": ["The front page is waiting."],
        },
        "projects": [
            {
                "id": "desk",
                "kicker": "Desk",
                "headline": "Standing copy",
                "when": "Saturday",
                "paragraphs": ["Unchanged unless the inbox says otherwise."],
            }
        ],
        "articles": [
            {
                "id": "clip",
                "kicker": "Worth reading",
                "headline": "Standing clip",
                "source": "Desk",
                "when": "Saturday",
                "href": "https://example.com/clip",
                "paragraphs": ["A clip."],
            }
        ],
        "jobs": {
            "note": "Standing classifieds.",
            "source": "public-boards",
            "dynatrace": [],
            "zvm": [],
        },
    }


class ComposeTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)
        (self.root / "data").mkdir()
        (self.root / "inbox").mkdir()
        (self.root / "data" / "edition.json").write_text(
            json.dumps(base_edition()), encoding="utf-8"
        )

    def tearDown(self):
        self.tmp.cleanup()

    def test_empty_inbox_keeps_copy_and_writes_browser_file(self):
        edition = compose_edition.compose(self.root, published="2026-11-29T19:40:00-05:00")
        self.assertEqual(edition["lead"]["headline"], "A quiet morning")
        self.assertEqual(edition["published"], "2026-11-29T19:40:00-05:00")
        script = (self.root / "data" / "edition.js").read_text(encoding="utf-8")
        self.assertTrue(script.startswith("window.EDITION = "))
        self.assertIn("A quiet morning", script)

    def test_job_object_replaces_classifieds(self):
        payload = {
            "dynatrace": [
                {
                    "title": "Observability engineer",
                    "company": "Northwind",
                    "where": "Remote",
                    "url": "https://example.com/dt",
                }
            ],
            "zvm": [
                {
                    "title": "z/VM programmer",
                    "url": "https://example.com/zvm",
                }
            ],
        }
        (self.root / "inbox" / "jobs.json").write_text(json.dumps(payload), encoding="utf-8")
        edition = compose_edition.compose(self.root, published="2026-11-29T19:40:00-05:00")
        self.assertEqual(edition["jobs"]["source"], "daily-search")
        self.assertEqual(edition["jobs"]["dynatrace"][0]["company"], "Northwind")
        self.assertEqual(edition["jobs"]["zvm"][0]["title"], "z/VM programmer")
        self.assertEqual(edition["projects"][0]["headline"], "Standing copy")

    def test_flat_job_list_uses_desk_field(self):
        rows = [
            {"desk": "z/VM", "title": "Systems programmer", "url": "https://example.com/a"},
            {"desk": "dt", "title": "Davis engineer", "href": "https://example.com/b"},
            {"title": "Missing url"},
        ]
        (self.root / "inbox" / "jobs.json").write_text(json.dumps(rows), encoding="utf-8")
        edition = compose_edition.compose(self.root, published="2026-11-29T19:40:00-05:00")
        self.assertEqual(len(edition["jobs"]["zvm"]), 1)
        self.assertEqual(edition["jobs"]["dynatrace"][0]["title"], "Davis engineer")

    def test_empty_jobs_file_does_not_wipe_the_edition(self):
        (self.root / "inbox" / "jobs.json").write_text("[]", encoding="utf-8")
        with self.assertRaises(SystemExit):
            compose_edition.compose(self.root, published="2026-11-29T19:40:00-05:00")
        self.assertFalse((self.root / "data" / "edition.js").exists())

    def test_articles_and_lead_merge(self):
        articles = [
            {
                "headline": "A new clip",
                "url": "https://example.com/new",
                "paragraphs": "One paragraph is enough.",
            }
        ]
        (self.root / "inbox" / "articles.json").write_text(json.dumps(articles), encoding="utf-8")
        (self.root / "inbox" / "lead.json").write_text(
            json.dumps({"deck": "A shorter deck for the second edition of the paper."}),
            encoding="utf-8",
        )
        edition = compose_edition.compose(self.root, published="2026-11-29T19:40:00-05:00")
        self.assertEqual(edition["articles"][0]["headline"], "A new clip")
        self.assertEqual(edition["articles"][0]["paragraphs"], ["One paragraph is enough."])
        self.assertEqual(
            edition["lead"]["deck"], "A shorter deck for the second edition of the paper."
        )
        self.assertEqual(edition["lead"]["headline"], "A quiet morning")

    def test_duplicate_headlines_get_distinct_ids(self):
        projects = [
            {"headline": "Status update", "paragraphs": ["One."]},
            {"headline": "Status update", "paragraphs": ["Two."]},
        ]
        articles = [
            {
                "headline": "Status update",
                "url": "https://example.com/a",
                "paragraphs": ["Clip."],
            }
        ]
        (self.root / "inbox" / "projects.json").write_text(json.dumps(projects), encoding="utf-8")
        (self.root / "inbox" / "articles.json").write_text(json.dumps(articles), encoding="utf-8")
        edition = compose_edition.compose(self.root, published="2026-11-29T19:40:00-05:00")
        ids = [item["id"] for item in edition["projects"] + edition["articles"]]
        self.assertEqual(len(ids), len(set(ids)))
        self.assertEqual(edition["articles"][0]["id"], "status-update")
        self.assertEqual(
            [item["id"] for item in edition["projects"]],
            ["status-update-2", "status-update-3"],
        )

    def test_accept_deck_strips_thinking_and_rejects_rambling(self):
        good = compose_edition.accept_deck(
            "<think>secret</think> The desks filed early, and the classifieds are full."
        )
        self.assertEqual(good, "The desks filed early, and the classifieds are full.")
        self.assertIsNone(compose_edition.accept_deck("Too short."))
        self.assertIsNone(compose_edition.accept_deck("Line one stays.\nLine two does not."))


if __name__ == "__main__":
    unittest.main()
