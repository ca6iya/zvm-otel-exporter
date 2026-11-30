(function () {
  const edition = window.EDITION;
  const root = document.getElementById("sheet");

  function el(tag, className, text) {
    const node = document.createElement(tag);
    if (className) node.className = className;
    if (text != null) node.textContent = text;
    return node;
  }

  function safeHttp(url) {
    if (!url) return "";
    try {
      const parsed = new URL(url, window.location.href);
      if (parsed.protocol === "http:" || parsed.protocol === "https:") return parsed.href;
    } catch (err) {
      return "";
    }
    return "";
  }

  function link(url, label, className) {
    const href = safeHttp(url);
    const node = href ? el("a", className, label) : el("span", className, label);
    if (href) {
      node.href = href;
      node.target = "_blank";
      node.rel = "noopener noreferrer";
    }
    return node;
  }

  function formatDate(iso) {
    const date = new Date(iso);
    if (Number.isNaN(date.getTime())) return iso || "";
    return new Intl.DateTimeFormat("en-US", {
      weekday: "long",
      year: "numeric",
      month: "long",
      day: "numeric",
      timeZone: "America/New_York",
    }).format(date);
  }

  function findStory(id) {
    const pools = []
      .concat(edition.projects || [])
      .concat(edition.articles || []);
    return pools.find(function (item) {
      return item.id === id;
    });
  }

  function kicker(item) {
    const node = el("p", "kicker");
    if (item.late) node.append(el("span", "late", "Late"));
    node.append(document.createTextNode((item.late ? " " : "") + (item.kicker || "")));
    return node;
  }

  function paragraphs(parent, items) {
    (items || []).forEach(function (copy) {
      parent.append(el("p", "", copy));
    });
  }

  function renderMasthead() {
    const header = el("header", "masthead");
    header.append(el("p", "nameplate", edition.nameplate || "The"));
    const word = el("h1", "wordmark", edition.masthead || "Daily News");
    header.append(word);
    header.append(el("p", "subtitle", edition.subtitle || ""));
    const ornament = el("div", "ornament");
    ornament.setAttribute("aria-hidden", "true");
    ornament.append(el("span"));
    header.append(ornament);
    const line = el("p", "dateline");
    line.append(el("span", "", formatDate(edition.published)));
    line.append(el("span", "edition", edition.edition || "Evening Edition"));
    line.append(el("span", "", edition.price || ""));
    header.append(line);
    header.append(
      el(
        "p",
        "folio",
        [edition.place, "Vol. " + edition.volume + ", No. " + edition.number, edition.weather]
          .filter(Boolean)
          .join("  ·  ")
      )
    );
    root.append(header);
  }

  function renderNav(story) {
    const nav = el("nav", "nav");
    nav.setAttribute("aria-label", "Edition");
    const items = story
      ? [["Front page", "#"]]
      : [
          ["Front page", "#top"],
          ["The desks", "#desks"],
          ["Reading", "#reading"],
          ["Classifieds", "#classifieds"],
        ];
    items.forEach(function (pair, index) {
      const anchor = el("a", "", pair[0]);
      anchor.href = pair[1];
      if (!story && index === 0) anchor.setAttribute("aria-current", "page");
      nav.append(anchor);
    });
    root.append(nav);
  }

  function renderLead() {
    const lead = edition.lead || {};
    const article = el("article", "lead");
    article.append(kicker(lead));
    article.append(el("h2", "", lead.headline || ""));
    if (lead.deck) article.append(el("p", "deck", lead.deck));
    if (lead.byline) article.append(el("p", "byline", lead.byline));
    const copy = el("div", "copy");
    paragraphs(copy, lead.paragraphs);
    article.append(copy);
    return article;
  }

  function renderIndex() {
    const section = el("section", "index");
    section.append(el("h2", "section-label", "In this edition"));
    const list = el("ol");
    (edition.projects || []).concat(edition.articles || []).forEach(function (item) {
      const row = el("li");
      const anchor = el("a", "", item.headline || item.kicker || "Story");
      anchor.href = "#story=" + encodeURIComponent(item.id);
      row.append(anchor);
      list.append(row);
    });
    section.append(list);
    return section;
  }

  function renderRailJobs() {
    const section = el("section", "rail-jobs");
    section.append(el("h2", "section-label", "Help wanted"));
    const list = el("ul");
    [
      ["Dynatrace", (edition.jobs && edition.jobs.dynatrace) || []],
      ["z/VM", (edition.jobs && edition.jobs.zvm) || []],
    ].forEach(function (pair) {
      pair[1].slice(0, 2).forEach(function (job) {
        const row = el("li");
        row.append(el("span", "desk-name", pair[0]));
        const label = job.title + (job.company ? ", " + job.company : "");
        row.append(link(job.url, label));
        list.append(row);
      });
    });
    if (!list.childNodes.length) list.append(el("li", "", "No listings filed."));
    const more = el("p");
    const moreLink = el("a", "continued", "All the classifieds");
    moreLink.href = "#classifieds";
    more.append(moreLink);
    section.append(list, more);
    return section;
  }

  function renderDesks() {
    const section = el("section", "band");
    section.id = "desks";
    section.append(el("h2", "", "The desks"));
    const grid = el("div", "desk-grid");
    (edition.projects || []).forEach(function (item) {
      const card = el("article", "desk-card");
      card.append(kicker(item));
      card.append(el("h3", "", item.headline || ""));
      if (item.when) card.append(el("p", "when", item.when));
      const copy = item.paragraphs || [];
      if (copy[0]) card.append(el("p", "", copy[0]));
      const more = el("p");
      const anchor = el("a", "continued", copy.length > 1 ? "Continued inside" : "The desk note");
      anchor.href = "#story=" + encodeURIComponent(item.id);
      more.append(anchor);
      card.append(more);
      grid.append(card);
    });
    section.append(grid);
    return section;
  }

  function renderReading() {
    const section = el("section", "band");
    section.id = "reading";
    section.append(el("h2", "", "Worth reading"));
    const grid = el("div", "reading-grid");
    (edition.articles || []).forEach(function (item) {
      const card = el("article", "clip");
      card.append(kicker(item));
      card.append(el("h3", "", item.headline || ""));
      const meta = [item.source, item.when].filter(Boolean).join(" · ");
      if (meta) card.append(el("p", "source", meta));
      if ((item.paragraphs || [])[0]) card.append(el("p", "", item.paragraphs[0]));
      const more = el("p");
      const anchor = el("a", "continued", "Read the clip");
      anchor.href = "#story=" + encodeURIComponent(item.id);
      more.append(anchor);
      card.append(more);
      grid.append(card);
    });
    section.append(grid);
    return section;
  }

  function renderAd(job) {
    const ad = el("article", "ad");
    ad.append(el("h4", "", job.title || "Listing"));
    const bits = [job.company, job.where, job.terms, job.posted].filter(Boolean);
    if (bits.length) ad.append(el("p", "meta", bits.join(" · ")));
    if (job.summary) ad.append(el("p", "", job.summary));
    const more = el("p");
    more.append(link(job.url, "The posting", "continued"));
    ad.append(more);
    return ad;
  }

  function renderJobs() {
    const section = el("section", "band");
    section.id = "classifieds";
    section.append(el("h2", "", "Classifieds"));
    const jobs = edition.jobs || {};
    if (jobs.note) section.append(el("p", "jobs-note", jobs.note));
    const grid = el("div", "classifieds");
    [
      ["Dynatrace", jobs.dynatrace || []],
      ["z/VM", jobs.zvm || []],
    ].forEach(function (pair) {
      const column = el("div");
      column.append(el("h3", "", pair[0]));
      const ads = el("div", "ads");
      if (!pair[1].length) ads.append(el("p", "", "None filed."));
      pair[1].forEach(function (job) {
        ads.append(renderAd(job));
      });
      column.append(ads);
      grid.append(column);
    });
    section.append(grid);
    return section;
  }

  function renderStory(story) {
    const article = el("article", "story");
    article.append(kicker(story));
    article.append(el("h2", "", story.headline || ""));
    const meta = [story.source, story.when].filter(Boolean).join(" · ");
    if (meta) article.append(el("p", "source", meta));
    if (story.deck) article.append(el("p", "deck", story.deck));
    paragraphs(article, story.paragraphs);
    if (story.href) {
      const repo = el("p", "repo");
      repo.append(link(story.href, story.hrefLabel || "The source", ""));
      article.append(repo);
    }
    const back = el("p");
    const anchor = el("a", "back", "Back to the front page");
    anchor.href = "#";
    back.append(anchor);
    article.append(back);
    return article;
  }

  function renderColophon() {
    const note =
      "Set in Homelab. Project notes are from the GitHub desks. Classifieds carry the date they were captured. The composer in scripts/ replaces this edition when the daily search files inbox/jobs.json.";
    root.append(el("p", "colophon", note));
  }

  function render() {
    if (!edition) {
      root.replaceChildren(
        el("p", "loading", "The edition file did not load. Open this page from daily-news/index.html.")
      );
      return;
    }
    document.title = "The " + (edition.masthead || "Daily News");
    root.replaceChildren();
    const params = new URLSearchParams((location.hash || "").replace(/^#/, ""));
    const story = params.get("story") ? findStory(params.get("story")) : null;
    renderMasthead();
    renderNav(story);
    if (story) {
      root.append(renderStory(story));
    } else if (params.get("story")) {
      const missing = el("p", "jobs-note", "That story is not in this edition.");
      root.append(missing);
      root.append(renderLead());
    } else {
      const front = el("div", "front");
      front.id = "top";
      const rail = el("aside", "rail");
      rail.append(renderIndex(), renderRailJobs());
      front.append(renderLead(), rail);
      root.append(front, renderDesks(), renderReading(), renderJobs());
    }
    renderColophon();
    const heading = story ? root.querySelector(".story h2") : null;
    if (heading) {
      heading.tabIndex = -1;
      heading.focus({ preventScroll: true });
      heading.scrollIntoView({ block: "start" });
      return;
    }
    const sectionId = (location.hash || "").replace(/^#/, "");
    if (!sectionId || sectionId === "top" || sectionId.startsWith("story=")) {
      window.scrollTo(0, 0);
      return;
    }
    const section = document.getElementById(sectionId);
    if (section) section.scrollIntoView({ block: "start" });
  }

  window.addEventListener("hashchange", render);
  render();
})();
