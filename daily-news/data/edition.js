window.EDITION = {
  "masthead": "Daily News",
  "nameplate": "The",
  "subtitle": "Projects, reading, and the help-wanted desk",
  "edition": "Evening Edition",
  "volume": "I",
  "number": "1",
  "published": "2026-11-29T19:40:00-05:00",
  "place": "Homelab",
  "price": "Five cents",
  "weather": "Clear",
  "lead": {
    "kicker": "City desk",
    "headline": "Two desks file before the evening edition closes",
    "deck": "LolaFi told a local model to stop thinking. FaltaEnPR started filing quote drafts. Two z/VM pull requests are still open beside the guest reader.",
    "byline": "The project desk",
    "paragraphs": [
      "Sunday's copy closed from two desks that both shipped. At 7:04 p.m. Eastern, LolaFi merged the fix that tells a local chat model to stop thinking. Qwen 3.5, asked to build a mix, had been spending about a minute and a half inside its own reasoning and then hitting the read timeout. With thinking turned off, that same prompt came back in about five seconds.",
      "Before lunch, FaltaEnPR merged quote posts drawn from a recent search. Weekday discover now queues those drafts, and publishing them stays on X. A nightly backup of queue.db followed in the afternoon.",
      "The z/VM exporter has not merged since November 22, when the in-process guest reader landed. Two pull requests from that day are still open: runtime totals for Java, Tomcat, WebLogic, and an HTTP server, and collector templates for Dynatrace, Grafana, and Splunk. z/VM Play's last merge was November 24, CP text capture for the VM/370 exporter, and a README that no longer points at a home directory. A status pass on z/VM Play was still open when this edition went to press. Civic Nearby and the Feilong fork have nothing newer than that week.",
      "The help-wanted column is filled from public boards on this date. The daily Dynatrace and z/VM search replaces it by dropping inbox/jobs.json and running the composer. This edition could not see the channel where that search posts."
    ]
  },
  "projects": [
    {
      "id": "lolafi",
      "kicker": "LolaFi",
      "late": true,
      "headline": "Local models stop thinking, and a long press fills the queue",
      "when": "Sunday, 7:04 p.m. ET",
      "href": "https://github.com/ca6iya/lolafi-native",
      "hrefLabel": "lolafi-native",
      "paragraphs": [
        "Pull request 66 merged at 7:04 p.m. Local chat models now get think set to false, a longer read timeout, and mixes capped at 30 tracks. On Ollama 0.21 with qwen3.5-64k, a mix prompt that spent 95.7 seconds thinking came back in 5.0 seconds.",
        "Model discovery no longer offers embedding and image models as if they were chat models. A long press on an album, a playlist, or a song opens play, shuffle, and queue. Pull request 65, merged at 6:33 p.m., binds a queued scrobble to the account that created it."
      ]
    },
    {
      "id": "faltaenpr",
      "kicker": "FaltaEnPR",
      "late": true,
      "headline": "Quote drafts file from the weekday search",
      "when": "Sunday, 12:30 p.m. ET",
      "href": "https://github.com/ca6iya/faltaenpr",
      "hrefLabel": "faltaenpr",
      "paragraphs": [
        "Pull request 46 merged at 11:53 a.m. Weekday discover queues quote drafts from a recent search. Publishing those drafts is X-only, through the quoted post, and the drafts stay out of the expire-open sweep.",
        "Pull request 45 repaired main after the line-bank merge. At 12:30 p.m. the homelab agent added a nightly backup script for queue.db."
      ]
    },
    {
      "id": "zvm-otel-exporter",
      "kicker": "z/VM exporter",
      "headline": "The guest reader is in. Two pull requests are still open",
      "when": "November 22",
      "href": "https://github.com/ca6iya/zvm-otel-exporter",
      "hrefLabel": "zvm-otel-exporter",
      "paragraphs": [
        "Pull request 17 merged the in-process zvm-agent. It reads proc, sysinfo, and hypfs, and it does not open monreader. Pull requests 18 and 16 are still open: Java, Tomcat, WebLogic, and HTTP process totals, and collector templates for Dynatrace, Grafana, and Splunk.",
        "The Feilong scrape is unchanged. The VM00 name is the guest, and its control program is the hypervisor. Light mode on the open runtime pull request skips the process scan. The roadmap issues filed with the state-change events are open beside the two pull requests."
      ]
    },
    {
      "id": "zvm-play",
      "kicker": "z/VM Play",
      "headline": "CP text can be captured; the live pass is still open",
      "when": "November 24",
      "href": "https://github.com/ca6iya/zvm_play",
      "hrefLabel": "zvm_play",
      "paragraphs": [
        "Pull request 1 merged capture of VM/370 INDICATE, QUERY NAMES, and IPL text for the VM/370 exporter. The exporter still does not send Hercules commands. The live capture, after start-vm.sh on a host that has DASD, was still unchecked.",
        "Pull request 2 took the home-directory paths out of the README. A question about what is left was still open when this edition closed."
      ]
    },
    {
      "id": "vm370",
      "kicker": "VM/370 exporter",
      "headline": "The public exporter has not moved since Tuesday",
      "when": "November 24",
      "href": "https://github.com/ca6iya/vm370-otel-exporter",
      "hrefLabel": "vm370-otel-exporter",
      "paragraphs": [
        "vm370-otel-exporter last received a push on November 24. It is the consumer of the CP text that z/VM Play now knows how to capture."
      ]
    },
    {
      "id": "feilong",
      "kicker": "Feilong",
      "headline": "The fork has not moved since November 20",
      "when": "November 20",
      "href": "https://github.com/ca6iya/feilong",
      "hrefLabel": "feilong",
      "paragraphs": [
        "The local fork of the Open Mainframe Project connector last received a push on November 20. The GS UK session on November 3 is the freshest public account of the API, and it is in the reading column."
      ]
    },
    {
      "id": "civic-nearby",
      "kicker": "Civic Nearby",
      "headline": "No new commits since November 22",
      "when": "November 22",
      "href": "https://github.com/ca6iya/civic-nearby",
      "hrefLabel": "civic-nearby",
      "paragraphs": [
        "The last push was November 22. Nothing new landed for this edition."
      ]
    }
  ],
  "articles": [
    {
      "id": "otel-mainframe",
      "kicker": "Worth reading",
      "headline": "OpenTelemetry on the mainframe, without touching the code",
      "source": "Daniel Wiegand, IBM, at GS UK Forge",
      "when": "Session of November 2, 2026",
      "href": "https://openmainframeproject.org/gs-uk/open-mainframe-project-at-gs-uk-forge-2026-monday-and-tuesday-sessions/",
      "paragraphs": [
        "Daniel Wiegand used the Open Mainframe Project stream at GS UK Forge to walk through zero-code instrumentation, the first z/OS semantic conventions, and what it takes to run the Collector on z/OS. The session note treats 2026 as the year OpenTelemetry graduated at the CNCF, and treats eBPF instrumentation as close to a 1.0 release.",
        "Read it next to the guest reader. That reader is the other way to get signals off a Linux guest on z/VM: from inside the guest, without a new Feilong call."
      ]
    },
    {
      "id": "feilong-talk",
      "kicker": "Worth reading",
      "headline": "Feilong, as IBM described it at GS UK",
      "source": "Walter Church, IBM",
      "when": "Session of November 3, 2026",
      "href": "https://openmainframeproject.org/gs-uk/open-mainframe-project-at-gs-uk-forge-2026-monday-and-tuesday-sessions/",
      "paragraphs": [
        "Walter Church's session is the public account of Feilong as a guest lifecycle API: provision, configure, scale, and decommission Linux virtual machines on z/VM. The exporter still scrapes through that API. The talk is the short version of why a second, in-guest reader was worth building beside it."
      ]
    },
    {
      "id": "dynatrace-omp",
      "kicker": "Worth reading",
      "headline": "Dynatrace on the open-source mainframe stream",
      "source": "Jessielaine Punongbayan, Dynatrace",
      "when": "Session of November 3, 2026",
      "href": "https://openmainframeproject.org/gs-uk/open-mainframe-project-at-gs-uk-forge-2026-monday-and-tuesday-sessions/",
      "paragraphs": [
        "The same Tuesday stream included Dynatrace on securing, monitoring, and scaling with the newer open-source mainframe work, including Zowe and Feilong. It is useful context for the Dynatrace dashboards already in the exporter, and for the help-wanted column beside this one."
      ]
    },
    {
      "id": "oneagent-349",
      "kicker": "Worth reading",
      "headline": "OneAgent 1.349 traces z/OS Connect into CICS and IMS",
      "source": "Dynatrace documentation",
      "when": "Updated November 20, 2026",
      "href": "https://docs.dynatrace.com/docs/whats-new/oneagent/sprint-349",
      "paragraphs": [
        "OneAgent 1.349 started its rollout on November 9, and the notes were updated on November 20. The mainframe line that matters here is z/OS Connect 3.0 Enterprise Edition, which now traces into CICS and IMS.",
        "The same release traces HTTPX2 in Python, drops the ptrace requirement for static Go monitoring, and stamps logs, spans, and metrics with the cloud resource id. The notes list five breaking changes. Read those before planning an upgrade."
      ]
    }
  ],
  "jobs": {
    "note": "Public listings captured for the Sunday, November 29, 2026 edition. They are not the output of the daily search. Drop inbox/jobs.json and run the composer to replace this column. A posting may already have closed.",
    "source": "public-boards",
    "dynatrace": [
      {
        "title": "Senior Incident Commander, Site Reliability Engineering",
        "company": "Dynatrace",
        "where": "Remote, United States",
        "posted": "Listed within the week of this edition",
        "terms": "Full time",
        "summary": "A follow-the-sun incident command seat: process, customer updates, and blameless postmortems. The listing is filed from Waltham.",
        "url": "https://www.linkedin.com/jobs/view/senior-incident-commander-site-reliability-engineering-remote-us-at-dynatrace-4229023246"
      },
      {
        "title": "Senior Site Reliability Engineer",
        "company": "Dynatrace",
        "where": "Hybrid, Detroit",
        "posted": "Open on the Dynatrace careers page",
        "terms": "Full time",
        "summary": "Production incidents and monitoring configuration for the Dynatrace engineering org. The careers page marks it hybrid in Detroit.",
        "url": "https://www.dynatrace.com/careers/jobs/1447604400/"
      },
      {
        "title": "Senior Dynatrace Observability Engineer",
        "company": "Derex Technologies",
        "where": "Remote",
        "posted": "Published November 2, 2026",
        "terms": "Contract",
        "summary": "OneAgent, ActiveGate, Davis, DQL, and dashboard work for an enterprise observability seat. The board also names Atlanta.",
        "url": "https://jobs.smartrecruiters.com/derextechnologiesinc/744000159215240"
      }
    ],
    "zvm": [
      {
        "title": "Mainframe z/VM System Programmer",
        "company": "Broadcom",
        "where": "See the posting",
        "posted": "Published October 15, 2026",
        "terms": "Full time",
        "summary": "z/VM administration, guests for z/OS, z/VM, and z/VSE, and the Broadcom VM product set. The posting lists a base range of $109,700 to $175,500.",
        "url": "https://broadcom.wd1.myworkdayjobs.com/en-US/External_Career/job/Mainframe-z-VM-System-programmer_R027413"
      },
      {
        "title": "Mainframe z/VM and Linux Engineer",
        "company": "Compu-Vision Consulting",
        "where": "Hybrid, several U.S. cities",
        "posted": "Listed November 6, 2026",
        "terms": "Six-month contract",
        "summary": "z/VM 7.x, Linux on Z, DirMaint, VMSES, and HMC, three days on site. Cities on the listing include Phoenix, Plano, Charlotte, Richmond, Jacksonville, Pennington, and Chicago.",
        "url": "https://www.itjobboard.net/job/17081638/mainframe-z-vm-linux-engineer-dp/"
      },
      {
        "title": "System Programmer, Mainframe z/VM",
        "company": "Kyndryl",
        "where": "Mexico City",
        "posted": "Published October 26, 2026",
        "terms": "Full time",
        "summary": "z/OS and z/VM administration, patching, and incident work. Two years is the stated floor. This one is not a U.S. seat.",
        "url": "https://kyndryl.wd5.myworkdayjobs.com/en-US/KyndrylProfessionalCareers/job/System-Programmer-Mainframe-z-VM_R-69270-1"
      },
      {
        "title": "z/VM System Programmer",
        "company": "Brilliant Infotech",
        "where": "Remote, United States",
        "posted": "The board said more than 30 days ago",
        "terms": "Contract",
        "summary": "VMSES, DirMaint, z/VSE under z/VM, and Broadcom VM products. The board asks for ten years. Treat the date as stale until the daily search confirms it.",
        "url": "https://www.iitjobs.com/job/zvm-system-programmer-usa-570719"
      }
    ]
  }
};
