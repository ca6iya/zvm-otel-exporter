Drop the daily search here, then run the composer from the `daily-news` directory:

```bash
python3 scripts/compose_edition.py
```

`jobs.json` replaces the classifieds. Use the shape in `jobs.example.json`, or a single list of objects with `"desk": "dynatrace"` or `"desk": "zvm"`. Each listing needs a title and an http(s) url.

`articles.json` replaces the reading column. `projects.json` replaces the desks. `lead.json` replaces the fields it includes (`headline`, `deck`, `kicker`, `byline`, `paragraphs`). These four files are gitignored so a nightly run does not have to commit.

To have local Qwen tighten the lead deck, with thinking off:

```bash
DAILY_NEWS_MODEL=qwen3.5-64k python3 scripts/compose_edition.py --voice
```

`OLLAMA_HOST` defaults to `http://127.0.0.1:11434`. If Ollama is down, the composer keeps the deck it already has.
