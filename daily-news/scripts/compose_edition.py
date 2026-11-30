#!/usr/bin/env python3
"""Merge inbox drops into the daily edition and write the browser copy.

The page reads data/edition.js so it opens from disk. This script rewrites
that file, and data/edition.json, after applying inbox/jobs.json,
inbox/articles.json, inbox/projects.json, and inbox/lead.json when they exist.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import sys
import urllib.error
import urllib.request
from datetime import datetime
from pathlib import Path
from zoneinfo import ZoneInfo

ZONE = ZoneInfo("America/New_York")
THINK = re.compile(r"<think>.*?</think>", re.DOTALL | re.IGNORECASE)


def load_json(path: Path):
    return json.loads(path.read_text(encoding="utf-8"))


def write_edition(edition: dict, root: Path) -> None:
    data = root / "data"
    data.mkdir(parents=True, exist_ok=True)
    payload = json.dumps(edition, indent=2, ensure_ascii=False) + "\n"
    (data / "edition.json").write_text(payload, encoding="utf-8")
    js = "window.EDITION = " + json.dumps(edition, ensure_ascii=False, indent=2) + ";\n"
    (data / "edition.js").write_text(js, encoding="utf-8")


def accept_deck(text: str) -> str | None:
    """Keep a one-sentence deck. Reject anything that looks like a transcript."""
    cleaned = THINK.sub("", text or "").strip().strip('"')
    if not cleaned or "\n" in cleaned:
        return None
    if len(cleaned) > 320 or len(cleaned) < 20:
        return None
    lowered = cleaned.lower()
    if "as an ai" in lowered or "here is" in lowered:
        return None
    return cleaned


def _http(url: str) -> str:
    value = str(url or "").strip()
    if value.startswith(("http://", "https://")):
        return value
    return ""


def normalize_job(item: dict, desk: str) -> dict | None:
    if not isinstance(item, dict):
        return None
    title = str(item.get("title") or "").strip()
    url = _http(item.get("url") or item.get("href"))
    if not title or not url:
        return None
    name = str(item.get("desk") or desk).strip().lower()
    if name in {"z/vm", "zvm", "mainframe"}:
        name = "zvm"
    elif name in {"dynatrace", "dt"}:
        name = "dynatrace"
    else:
        return None
    return {
        "desk": name,
        "title": title,
        "company": str(item.get("company") or "").strip(),
        "where": str(item.get("where") or item.get("location") or "").strip(),
        "posted": str(item.get("posted") or "").strip(),
        "terms": str(item.get("terms") or "").strip(),
        "summary": str(item.get("summary") or item.get("blurb") or "").strip(),
        "url": url,
    }


def merge_jobs(edition: dict, payload) -> None:
    found: list[dict] = []
    if isinstance(payload, list):
        rows = [(item, "") for item in payload]
    elif isinstance(payload, dict):
        rows = []
        for desk in ("dynatrace", "zvm"):
            for item in payload.get(desk) or []:
                rows.append((item, desk))
        for item in payload.get("jobs") or []:
            rows.append((item, ""))
    else:
        raise SystemExit("inbox/jobs.json must be a list or an object")
    for item, desk in rows:
        job = normalize_job(item, desk)
        if job:
            found.append(job)
    if not found:
        raise SystemExit("inbox/jobs.json had no listing with a title and an http(s) url")
    grouped = {"dynatrace": [], "zvm": []}
    for job in found:
        desk = job.pop("desk")
        grouped[desk].append(job)
    edition["jobs"] = {
        "note": "Filed by the daily search.",
        "source": "daily-search",
        "dynatrace": grouped["dynatrace"],
        "zvm": grouped["zvm"],
    }


def _paragraphs(value) -> list[str]:
    if isinstance(value, str):
        value = [value]
    if not isinstance(value, list):
        return []
    return [str(item).strip() for item in value if str(item).strip()]


def merge_articles(edition: dict, payload) -> None:
    rows = payload if isinstance(payload, list) else payload.get("articles")
    if not isinstance(rows, list):
        raise SystemExit("inbox/articles.json must be a list")
    used = _reserved_ids(edition, "articles")
    cleaned = []
    for item in rows:
        if not isinstance(item, dict):
            continue
        headline = str(item.get("headline") or "").strip()
        href = _http(item.get("href") or item.get("url"))
        if not headline or not href:
            continue
        cleaned.append(
            {
                "id": _allocate_id(item.get("id") or headline, used),
                "kicker": str(item.get("kicker") or "Worth reading").strip(),
                "headline": headline,
                "source": str(item.get("source") or "").strip(),
                "when": str(item.get("when") or "").strip(),
                "paragraphs": _paragraphs(item.get("paragraphs")),
                "href": href,
            }
        )
    if not cleaned:
        raise SystemExit("inbox/articles.json had no story with a headline and an http(s) link")
    edition["articles"] = cleaned


def merge_projects(edition: dict, payload) -> None:
    rows = payload if isinstance(payload, list) else payload.get("projects")
    if not isinstance(rows, list):
        raise SystemExit("inbox/projects.json must be a list")
    used = _reserved_ids(edition, "projects")
    cleaned = []
    for item in rows:
        if not isinstance(item, dict):
            continue
        headline = str(item.get("headline") or "").strip()
        if not headline:
            continue
        href = _http(item.get("href") or item.get("url"))
        cleaned.append(
            {
                "id": _allocate_id(item.get("id") or headline, used),
                "kicker": str(item.get("kicker") or item.get("name") or "Desk").strip(),
                "late": bool(item.get("late")),
                "headline": headline,
                "when": str(item.get("when") or "").strip(),
                "href": href,
                "hrefLabel": str(item.get("hrefLabel") or item.get("repo") or "").strip(),
                "paragraphs": _paragraphs(item.get("paragraphs")),
            }
        )
    if not cleaned:
        raise SystemExit("inbox/projects.json had no project with a headline")
    edition["projects"] = cleaned


def merge_lead(edition: dict, payload) -> None:
    if not isinstance(payload, dict):
        raise SystemExit("inbox/lead.json must be an object")
    lead = dict(edition.get("lead") or {})
    for key in ("kicker", "headline", "deck", "byline"):
        if payload.get(key):
            lead[key] = str(payload[key]).strip()
    if "paragraphs" in payload:
        lead["paragraphs"] = _paragraphs(payload.get("paragraphs"))
    if not lead.get("headline"):
        raise SystemExit("the lead needs a headline")
    edition["lead"] = lead


def _slug(value) -> str:
    text = re.sub(r"[^a-z0-9]+", "-", str(value).strip().lower()).strip("-")
    return (text or "item")[:80]


def _reserved_ids(edition: dict, replacing: str) -> set[str]:
    used = set()
    for key in ("projects", "articles"):
        if key == replacing:
            continue
        for item in edition.get(key) or []:
            if isinstance(item, dict) and item.get("id"):
                used.add(str(item["id"]))
    return used


def _allocate_id(base, used: set[str]) -> str:
    slug = _slug(base)
    candidate = slug
    number = 2
    while candidate in used:
        suffix = f"-{number}"
        candidate = f"{slug[: 80 - len(suffix)]}{suffix}"
        number += 1
    used.add(candidate)
    return candidate


def polish_deck(deck: str, headline: str, model: str, host: str) -> str:
    prompt = (
        "Rewrite this newspaper deck as one sentence under 240 characters. "
        "Do not add facts. Return only the sentence.\n"
        f"Headline: {headline}\nDeck: {deck}"
    )
    body = json.dumps(
        {
            "model": model,
            "stream": False,
            "think": False,
            "messages": [{"role": "user", "content": prompt}],
        }
    ).encode()
    request = urllib.request.Request(
        host.rstrip("/") + "/api/chat",
        data=body,
        headers={"Content-Type": "application/json"},
    )
    with urllib.request.urlopen(request, timeout=180) as response:
        payload = json.load(response)
    text = payload.get("message", {}).get("content", "")
    return accept_deck(text) or deck


def compose(root: Path, published: str | None = None, voice: bool = False) -> dict:
    edition = load_json(root / "data" / "edition.json")
    inbox = root / "inbox"
    jobs = inbox / "jobs.json"
    articles = inbox / "articles.json"
    projects = inbox / "projects.json"
    lead = inbox / "lead.json"
    if jobs.is_file():
        merge_jobs(edition, load_json(jobs))
    if articles.is_file():
        merge_articles(edition, load_json(articles))
    if projects.is_file():
        merge_projects(edition, load_json(projects))
    if lead.is_file():
        merge_lead(edition, load_json(lead))
    if voice:
        model = os.environ.get("DAILY_NEWS_MODEL", "qwen3.5-64k")
        host = os.environ.get("OLLAMA_HOST", "http://127.0.0.1:11434")
        try:
            edition["lead"]["deck"] = polish_deck(
                edition["lead"].get("deck", ""),
                edition["lead"].get("headline", ""),
                model,
                host,
            )
        except (urllib.error.URLError, TimeoutError, OSError) as exc:
            print(f"local model skipped: {exc}", file=sys.stderr)
    if published:
        edition["published"] = published
    else:
        edition["published"] = datetime.now(ZONE).replace(microsecond=0).isoformat()
    write_edition(edition, root)
    return edition


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Compose the Daily News edition.")
    parser.add_argument(
        "--root",
        type=Path,
        default=Path(__file__).resolve().parents[1],
        help="daily-news directory (default: the parent of this script)",
    )
    parser.add_argument("--published", help="ISO timestamp to stamp, instead of now")
    parser.add_argument(
        "--voice",
        action="store_true",
        help="Ask local Ollama to tighten the lead deck. Thinking is off.",
    )
    args = parser.parse_args(argv)
    compose(args.root, published=args.published, voice=args.voice)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
