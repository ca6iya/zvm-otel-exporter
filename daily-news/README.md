# The Daily News

A one-page evening paper for the homelab: the desks that shipped, clips worth reading, and the Dynatrace and z/VM help-wanted column.

This directory is not part of the z/VM exporter. It is in this repository because the session that built it can only publish here. Move it to its own private `daily-news` repository when that exists.

## Read it

From this directory:

```bash
python3 -m http.server 8765 --bind 127.0.0.1
```

Open `http://127.0.0.1:8765/`. The page also opens from `index.html` on disk, because `data/edition.js` is loaded as a script.

The front page jumps to the desks, the reading, and the classifieds. A headline opens the inside page.

## The daily search

The classifieds in this edition were copied from public boards on November 29, 2026. They are standing copy until the daily Dynatrace and z/VM search files its own list.

1. Write the search output to `inbox/jobs.json`. The shape is in `inbox/jobs.example.json`. A flat list works too if each row has `"desk": "dynatrace"` or `"desk": "zvm"`.
2. Run `python3 scripts/compose_edition.py`.

The composer stamps the edition in America/New_York and rewrites `data/edition.json` and `data/edition.js`. Inbox files are gitignored.

`inbox/articles.json`, `inbox/projects.json`, and `inbox/lead.json` replace those sections the same way. See `inbox/README.md`.

Local Qwen can tighten the lead deck, with thinking turned off. If Ollama is not running, the deck stays as it is.

```bash
DAILY_NEWS_MODEL=qwen3.5-64k python3 scripts/compose_edition.py --voice
```

## Checks

```bash
python3 scripts/test_compose_edition.py
```
