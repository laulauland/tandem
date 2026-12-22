//! On-site website and Markdown documentation renderer.
//!
//! Repository Markdown files (`ARCHITECTURE.md`, `docs/*.md`,
//! `docs/images/README.md`, `packages/sdk-ts/README.md`) are the single source
//! of truth. This module renders them into HTML for both the embedded forge
//! server routes and static website exports.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result};

mod docs_sources {
    include!(concat!(env!("OUT_DIR"), "/docs_sources.rs"));
}

pub const DEFAULT_DISPLAY_URL: &str = "https://forge.tailnet.ts.net";
const GITHUB_REPO_URL: &str = "https://github.com/laulauland/tandem";
const GITHUB_BLOB_BASE: &str = "https://github.com/laulauland/tandem/blob/main/";

pub const SITE_CSS: &str = include_str!("../assets/site.css");
pub const INSTALL_SH: &str = include_str!("../assets/install.sh");
pub const FONT_IBM_PLEX_MONO_400: &[u8] = include_bytes!("../assets/fonts/ibm-plex-mono-400.woff2");
pub const FONT_IBM_PLEX_MONO_500: &[u8] = include_bytes!("../assets/fonts/ibm-plex-mono-500.woff2");
pub const FONT_IBM_PLEX_MONO_600: &[u8] = include_bytes!("../assets/fonts/ibm-plex-mono-600.woff2");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavSection {
    Start,
    Guides,
    Reference,
}

impl NavSection {
    fn title(self) -> &'static str {
        match self {
            Self::Start => "Start",
            Self::Guides => "Guides",
            Self::Reference => "Reference",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct DocPage {
    pub route: &'static str,
    pub static_rel_path: &'static str,
    pub nav_label: &'static str,
    pub section: NavSection,
    pub repo_path: &'static str,
    pub description: &'static str,
    pub markdown: &'static str,
}

pub const DOC_PAGES: &[DocPage] = &[
    DocPage {
        route: "/docs",
        static_rel_path: "docs.html",
        nav_label: "Documentation",
        section: NavSection::Start,
        repo_path: "docs/README.md",
        description: "Guides and reference documentation for Tandem: self-hosting, operations, agent containers, architecture, and the TypeScript SDK.",
        markdown: docs_sources::DOCS_INDEX_MD,
    },
    DocPage {
        route: "/docs/self-hosting",
        static_rel_path: "docs/self-hosting.html",
        nav_label: "Self-hosting",
        section: NavSection::Guides,
        repo_path: "docs/self-hosting.md",
        description: "Run Tandem on your own Tailscale node with S3-compatible storage, systemd, GitHub mirroring, and an exe.dev VM walkthrough.",
        markdown: docs_sources::DOCS_SELF_HOSTING_MD,
    },
    DocPage {
        route: "/docs/ci",
        static_rel_path: "docs/ci.html",
        nav_label: "CI & sparse checkouts",
        section: NavSection::Guides,
        repo_path: "docs/ci.md",
        description: "Sparse monorepo checkouts, ephemeral CI checkouts, Tailscale tag:ci runners, and durable check reporting with Tandem.",
        markdown: docs_sources::DOCS_CI_MD,
    },
    DocPage {
        route: "/docs/operations",
        static_rel_path: "docs/operations.html",
        nav_label: "Operations",
        section: NavSection::Guides,
        repo_path: "docs/operations.md",
        description: "Monitor, compact, back up, upgrade, and recover a self-hosted Tandem forge.",
        markdown: docs_sources::DOCS_OPERATIONS_MD,
    },
    DocPage {
        route: "/docs/agent-images",
        static_rel_path: "docs/agent-images.html",
        nav_label: "Agent images",
        section: NavSection::Guides,
        repo_path: "docs/images/README.md",
        description: "Build and run Linux agent containers with pre-warmed local Tandem workspaces.",
        markdown: docs_sources::DOCS_AGENT_IMAGES_MD,
    },
    DocPage {
        route: "/architecture",
        static_rel_path: "architecture.html",
        nav_label: "Architecture",
        section: NavSection::Reference,
        repo_path: "ARCHITECTURE.md",
        description: "System boundaries, state ownership, S3 storage recovery, and Tailscale security model for Tandem.",
        markdown: docs_sources::DOCS_ARCHITECTURE_MD,
    },
    DocPage {
        route: "/docs/sdk",
        static_rel_path: "docs/sdk.html",
        nav_label: "TypeScript SDK",
        section: NavSection::Reference,
        repo_path: "packages/sdk-ts/README.md",
        description: "Zero-dependency TypeScript client (@tandem/sdk) for the Tandem forge HTTP API.",
        markdown: docs_sources::DOCS_SDK_MD,
    },
];

pub fn find_doc_page(route: &str) -> Option<&'static DocPage> {
    let normalized = route.trim_end_matches('/');
    let key = if normalized.is_empty() {
        "/"
    } else {
        normalized
    };
    DOC_PAGES.iter().find(|page| page.route == key)
}

fn display_url(public_url: &str) -> &str {
    let url = public_url.trim_end_matches('/');
    if url.starts_with("https://") || url.starts_with("http://") {
        url
    } else {
        DEFAULT_DISPLAY_URL
    }
}

pub fn render_homepage(public_url: &str) -> String {
    let effective_url = display_url(public_url);
    include_str!("../assets/homepage.html")
        .replace("@@TANDEM_PUBLIC_URL@@", &escape_html(effective_url))
}

pub fn render_doc_page(page: &DocPage, public_url: &str) -> String {
    let effective_url = display_url(public_url);
    let rendered = render_markdown(page.markdown, page.repo_path, effective_url);
    let title = rendered
        .title
        .clone()
        .unwrap_or_else(|| page.nav_label.to_string());
    let mut body = String::new();
    body.push_str("<article class=\"doc-article\">\n");
    body.push_str("  <header class=\"doc-header\">\n");
    body.push_str(&format!(
        "    <h1 id=\"top\">{}</h1>\n",
        escape_html(&title)
    ));
    body.push_str("  </header>\n");
    body.push_str(&rendered.html);
    body.push_str(&render_doc_pager(page));
    body.push_str("</article>\n");

    render_page_shell(
        &format!("{title} · Tandem"),
        page.description,
        page.route,
        &rendered.toc,
        &body,
    )
}

pub fn export_static_site(out_dir: &Path, public_url: &str) -> Result<()> {
    fs::create_dir_all(out_dir.join("docs"))
        .with_context(|| format!("create {}", out_dir.join("docs").display()))?;
    fs::create_dir_all(out_dir.join("fonts"))
        .with_context(|| format!("create {}", out_dir.join("fonts").display()))?;

    fs::write(out_dir.join("index.html"), render_homepage(public_url))
        .context("write index.html")?;
    fs::write(out_dir.join("site.css"), SITE_CSS).context("write site.css")?;
    fs::write(out_dir.join("install.sh"), INSTALL_SH).context("write install.sh")?;
    fs::write(
        out_dir.join("fonts/ibm-plex-mono-400.woff2"),
        FONT_IBM_PLEX_MONO_400,
    )
    .context("write ibm-plex-mono-400.woff2")?;
    fs::write(
        out_dir.join("fonts/ibm-plex-mono-500.woff2"),
        FONT_IBM_PLEX_MONO_500,
    )
    .context("write ibm-plex-mono-500.woff2")?;
    fs::write(
        out_dir.join("fonts/ibm-plex-mono-600.woff2"),
        FONT_IBM_PLEX_MONO_600,
    )
    .context("write ibm-plex-mono-600.woff2")?;

    for page in DOC_PAGES {
        let dest = out_dir.join(page.static_rel_path);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
        }
        fs::write(&dest, render_doc_page(page, public_url))
            .with_context(|| format!("write {}", dest.display()))?;
    }

    Ok(())
}

// ─── Shared Page Shell (Rex-inspired floating sidebar + active branch tree) ──

#[derive(Debug, Clone, PartialEq, Eq)]
struct TocEntry {
    id: String,
    label: String,
}

fn render_page_shell(
    page_title: &str,
    description: &str,
    active_route: &str,
    toc: &[TocEntry],
    main_html: &str,
) -> String {
    let sidebar_nav = render_sidebar_nav(active_route, toc);

    format!(
        r##"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <meta name="description" content="{description}">
  <title>{title}</title>
  <link rel="preload" href="/fonts/ibm-plex-mono-400.woff2" as="font" type="font/woff2" crossorigin>
  <link rel="preload" href="/fonts/ibm-plex-mono-500.woff2" as="font" type="font/woff2" crossorigin>
  <link rel="stylesheet" href="/site.css">
</head>
<body>
  <header class="site-nav">
    <a class="brand" href="/">Tandem</a>
    <button type="button" class="menu-toggle" aria-label="Toggle navigation" aria-expanded="false" aria-controls="mobile-nav">
      <svg viewBox="0 0 20 20" width="18" height="18" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" aria-hidden="true">
        <path class="bar-top" d="M3.5 7h13"/>
        <path class="bar-bottom" d="M3.5 13h13"/>
      </svg>
    </button>
  </header>

  <div id="mobile-nav" class="mobile-drawer" hidden>
    <nav class="sidebar-nav" aria-label="Mobile navigation">
      {sidebar_nav}
    </nav>
  </div>

  <div class="layout">
    <aside class="sidebar" aria-label="Documentation">
      <nav class="sidebar-nav">
        {sidebar_nav}
      </nav>
    </aside>

    <main class="content">
      {main_html}
      <footer class="page-footer">
        <span>Tandem &middot; headless, self-hosted version control</span>
        <nav aria-label="Footer">
          <a href="/">Home</a>
          <a href="/docs/self-hosting">Self-hosting</a>
          <a href="/architecture">Architecture</a>
          <a href="{github}" rel="noopener">GitHub</a>
        </nav>
      </footer>
    </main>
  </div>

  <script>
    (function () {{
      var timers = new WeakMap();
      function copyText(text) {{
        if (navigator.clipboard && window.isSecureContext) {{
          return navigator.clipboard.writeText(text);
        }}
        return new Promise(function (resolve, reject) {{
          var ta = document.createElement("textarea");
          ta.value = text;
          ta.setAttribute("readonly", "");
          ta.style.position = "fixed";
          ta.style.opacity = "0";
          document.body.appendChild(ta);
          ta.select();
          try {{
            document.execCommand("copy") ? resolve() : reject();
          }} catch (err) {{
            reject(err);
          }} finally {{
            document.body.removeChild(ta);
          }}
        }});
      }}
      document.querySelectorAll("[data-copy]").forEach(function (btn) {{
        var labelEl = btn.querySelector("[data-copy-label]") || btn;
        btn.dataset.origLabel = labelEl.textContent;
        btn.addEventListener("click", function () {{
          copyText(btn.getAttribute("data-copy") || "").then(function () {{
            btn.classList.add("is-copied");
            labelEl.textContent = "Copied \u2713";
            clearTimeout(timers.get(btn));
            timers.set(btn, setTimeout(function () {{
              btn.classList.remove("is-copied");
              labelEl.textContent = btn.dataset.origLabel;
            }}, 1800));
          }});
        }});
      }});

      document.querySelectorAll(".code-tabs").forEach(function (group) {{
        var tabs = Array.prototype.slice.call(group.querySelectorAll(".code-tab"));
        var panels = Array.prototype.slice.call(group.querySelectorAll(".code-tab-panel"));
        var copyBtn = group.querySelector(".copy-btn");
        tabs.forEach(function (tab, idx) {{
          tab.addEventListener("click", function () {{
            tabs.forEach(function (t, j) {{ t.setAttribute("aria-selected", String(j === idx)); }});
            panels.forEach(function (p, j) {{ p.hidden = j !== idx; }});
            if (copyBtn && panels[idx]) {{
              copyBtn.setAttribute("data-copy", panels[idx].getAttribute("data-panel-copy") || "");
            }}
          }});
        }});
      }});

      var toggle = document.querySelector(".menu-toggle");
      var drawer = document.getElementById("mobile-nav");
      if (toggle && drawer) {{
        toggle.addEventListener("click", function () {{
          var open = toggle.getAttribute("aria-expanded") === "true";
          toggle.setAttribute("aria-expanded", String(!open));
          drawer.hidden = open;
        }});
        drawer.querySelectorAll("a").forEach(function (link) {{
          link.addEventListener("click", function () {{
            toggle.setAttribute("aria-expanded", "false");
            drawer.hidden = true;
          }});
        }});
        document.addEventListener("keydown", function (ev) {{
          if (ev.key === "Escape" && !drawer.hidden) {{
            toggle.setAttribute("aria-expanded", "false");
            drawer.hidden = true;
          }}
        }});
      }}

      var links = Array.prototype.slice.call(document.querySelectorAll('.sidebar .toc-branches a[href^="#"]'));
      if (!links.length || !("IntersectionObserver" in window)) return;
      var byId = {{}};
      links.forEach(function (a) {{ byId[a.getAttribute("href").slice(1)] = a; }});
      var observer = new IntersectionObserver(function (entries) {{
        entries.forEach(function (entry) {{
          if (!entry.isIntersecting) return;
          links.forEach(function (a) {{ a.removeAttribute("aria-current"); }});
          var active = byId[entry.target.id];
          if (active) active.setAttribute("aria-current", "true");
        }});
      }}, {{ rootMargin: "-14% 0px -72% 0px", threshold: 0 }});
      Object.keys(byId).forEach(function (id) {{
        var el = document.getElementById(id);
        if (el) observer.observe(el);
      }});
    }})();
  </script>
</body>
</html>
"##,
        description = escape_html(description),
        title = escape_html(page_title),
        github = GITHUB_REPO_URL,
        sidebar_nav = sidebar_nav,
        main_html = main_html,
    )
}

fn render_sidebar_nav(active_route: &str, toc: &[TocEntry]) -> String {
    let mut out = String::new();
    let sections = [
        (NavSection::Start, vec![("/", "Overview")]),
        (
            NavSection::Guides,
            vec![
                ("/docs/self-hosting", "Self-hosting"),
                ("/docs/ci", "CI & sparse checkouts"),
                ("/docs/operations", "Operations"),
                ("/docs/agent-images", "Agent images"),
            ],
        ),
        (
            NavSection::Reference,
            vec![
                ("/architecture", "Architecture"),
                ("/docs/sdk", "TypeScript SDK"),
            ],
        ),
    ];

    for (section, items) in sections {
        out.push_str("<div class=\"nav-group\">\n");
        out.push_str(&format!(
            "  <p class=\"nav-group-title\">{}</p>\n",
            escape_html(section.title())
        ));
        out.push_str("  <ul class=\"nav-list\">\n");
        for (route, label) in items {
            let is_active = route == active_route;
            let current_attr = if is_active {
                " aria-current=\"page\""
            } else {
                ""
            };
            out.push_str("    <li>\n");
            out.push_str(&format!(
                "      <a class=\"nav-link\" href=\"{route}\"{current_attr}>{}</a>\n",
                escape_html(label)
            ));
            if is_active && !toc.is_empty() {
                out.push_str("      <ul class=\"toc-branches\">\n");
                for (idx, entry) in toc.iter().enumerate() {
                    let first_attr = if idx == 0 {
                        " aria-current=\"true\""
                    } else {
                        ""
                    };
                    out.push_str(&format!(
                        "        <li class=\"branch\"><a href=\"#{}\"{first_attr}>{}</a></li>\n",
                        escape_html(&entry.id),
                        escape_html(&entry.label)
                    ));
                }
                out.push_str("      </ul>\n");
            }
            out.push_str("    </li>\n");
        }
        out.push_str("  </ul>\n");
        out.push_str("</div>\n");
    }

    out.push_str(&format!(
        "<div class=\"nav-group nav-group-ext\">\n  <ul class=\"nav-list\">\n    <li><a class=\"nav-link\" href=\"{GITHUB_REPO_URL}\" rel=\"noopener\">GitHub<span class=\"ext-arrow\" aria-hidden=\"true\">&#8599;</span></a></li>\n  </ul>\n</div>\n"
    ));

    out
}

fn render_doc_pager(current: &DocPage) -> String {
    let idx = DOC_PAGES
        .iter()
        .position(|page| page.route == current.route);
    let Some(idx) = idx else {
        return String::new();
    };
    let prev = idx.checked_sub(1).and_then(|i| DOC_PAGES.get(i));
    let next = DOC_PAGES.get(idx + 1);

    let mut out = String::from("<nav class=\"doc-pager\" aria-label=\"Adjacent guides\">\n");
    if let Some(prev) = prev {
        out.push_str(&format!(
            "  <a class=\"pager-link pager-prev\" href=\"{}\"><span class=\"pager-dir\">&#8592; Previous</span><span class=\"pager-title\">{}</span></a>\n",
            prev.route,
            escape_html(prev.nav_label)
        ));
    } else {
        out.push_str(
            "  <a class=\"pager-link pager-prev\" href=\"/\"><span class=\"pager-dir\">&#8592; Home</span><span class=\"pager-title\">Overview</span></a>\n",
        );
    }
    if let Some(next) = next {
        out.push_str(&format!(
            "  <a class=\"pager-link pager-next\" href=\"{}\"><span class=\"pager-dir\">Next &#8594;</span><span class=\"pager-title\">{}</span></a>\n",
            next.route,
            escape_html(next.nav_label)
        ));
    }
    out.push_str("</nav>\n");
    out
}

// ─── Markdown Renderer ───────────────────────────────────────────────────────

struct RenderedMarkdown {
    title: Option<String>,
    toc: Vec<TocEntry>,
    html: String,
}

fn render_markdown(markdown: &str, repo_path: &str, public_url: &str) -> RenderedMarkdown {
    let lines: Vec<&str> = markdown.lines().collect();
    let mut i = 0;
    let mut title: Option<String> = None;
    let mut toc: Vec<TocEntry> = Vec::new();
    let mut slug_counts: HashMap<String, usize> = HashMap::new();
    let mut html = String::new();

    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();

        if trimmed.is_empty() {
            i += 1;
            continue;
        }

        // Fenced code block (single block or consecutive `tab="..."` group)
        if trimmed.starts_with("```") {
            let (first_lang, first_tab, first_code, next_idx) = parse_fenced_block(&lines, i);
            i = next_idx;

            if let Some(tab_label) = first_tab {
                let mut tabs = vec![(first_lang, tab_label, first_code)];
                loop {
                    let mut lookahead = i;
                    while lookahead < lines.len() && lines[lookahead].trim().is_empty() {
                        lookahead += 1;
                    }
                    if lookahead < lines.len() && lines[lookahead].trim().starts_with("```") {
                        let (lang, tab_opt, code, after) = parse_fenced_block(&lines, lookahead);
                        if let Some(label) = tab_opt {
                            tabs.push((lang, label, code));
                            i = after;
                            continue;
                        }
                    }
                    break;
                }
                html.push_str(&render_code_tabs(&tabs, public_url));
            } else if first_lang.eq_ignore_ascii_case("mermaid") {
                html.push_str(&render_arch_diagram(public_url));
            } else {
                let effective_code = rewrite_public_url_plain(&first_code, public_url);
                let label = if first_lang.is_empty() {
                    "text"
                } else {
                    first_lang.as_str()
                };
                html.push_str(&format!(
                    "<div class=\"code-block\">\n  <div class=\"code-head\">\n    <span class=\"code-label\">{}</span>\n    <button type=\"button\" class=\"copy-btn\" data-copy=\"{}\">Copy</button>\n  </div>\n  <pre><code>{}</code></pre>\n</div>\n",
                    escape_html(label),
                    escape_attr(&effective_code),
                    escape_html(&effective_code),
                ));
            }
            continue;
        }

        // Headings (#, ##, ###, ####)
        if let Some((level, heading_raw)) = parse_heading(trimmed) {
            let heading_plain = strip_inline_markup(heading_raw);
            if level == 1 && title.is_none() {
                title = Some(heading_plain);
                i += 1;
                continue;
            }
            let slug = unique_slug(&heading_plain, &mut slug_counts);
            if level == 2 {
                toc.push(TocEntry {
                    id: slug.clone(),
                    label: heading_plain,
                });
            }
            let rendered_heading =
                rewrite_public_url_html(&render_inline(heading_raw, repo_path), public_url);
            html.push_str(&format!(
                "<h{level} id=\"{slug}\">{rendered_heading}<a class=\"heading-anchor\" href=\"#{slug}\" aria-label=\"Link to section\">#</a></h{level}>\n"
            ));
            i += 1;
            continue;
        }

        // Horizontal rule
        if is_hr(trimmed) {
            html.push_str("<hr>\n");
            i += 1;
            continue;
        }

        // GFM pipe table
        if trimmed.contains('|') && i + 1 < lines.len() && is_table_separator(lines[i + 1].trim()) {
            let headers = split_table_row(trimmed);
            i += 2;
            let mut rows = Vec::new();
            while i < lines.len() {
                let row_trimmed = lines[i].trim();
                if row_trimmed.is_empty() || !row_trimmed.contains('|') {
                    break;
                }
                rows.push(split_table_row(row_trimmed));
                i += 1;
            }
            html.push_str(
                "<div class=\"table-wrap\">\n<table class=\"data-table\">\n<thead>\n<tr>",
            );
            for cell in &headers {
                html.push_str(&format!(
                    "<th>{}</th>",
                    rewrite_public_url_html(&render_inline(cell, repo_path), public_url)
                ));
            }
            html.push_str("</tr>\n</thead>\n<tbody>\n");
            for row in rows {
                html.push_str("<tr>");
                for cell in row {
                    html.push_str(&format!(
                        "<td>{}</td>",
                        rewrite_public_url_html(&render_inline(&cell, repo_path), public_url)
                    ));
                }
                html.push_str("</tr>\n");
            }
            html.push_str("</tbody>\n</table>\n</div>\n");
            continue;
        }

        // Blockquote
        if trimmed.starts_with("> ") || trimmed == ">" {
            let mut quote_lines = Vec::new();
            while i < lines.len() {
                let t = lines[i].trim();
                if let Some(rest) = t.strip_prefix("> ") {
                    quote_lines.push(rest);
                } else if t == ">" {
                    quote_lines.push("");
                } else {
                    break;
                }
                i += 1;
            }
            let joined = quote_lines.join(" ");
            html.push_str(&format!(
                "<blockquote><p>{}</p></blockquote>\n",
                rewrite_public_url_html(&render_inline(joined.trim(), repo_path), public_url)
            ));
            continue;
        }

        // Unordered list
        if parse_unordered_item(line).is_some() {
            html.push_str("<ul class=\"doc-list\">\n");
            while i < lines.len() {
                let Some(first) = parse_unordered_item(lines[i]) else {
                    break;
                };
                let mut item_parts = vec![first.to_string()];
                i += 1;
                while i < lines.len() {
                    let next = lines[i];
                    let next_trimmed = next.trim();
                    if next_trimmed.is_empty()
                        || parse_unordered_item(next).is_some()
                        || parse_ordered_item(next).is_some()
                        || parse_heading(next_trimmed).is_some()
                        || next_trimmed.starts_with("```")
                    {
                        break;
                    }
                    item_parts.push(next_trimmed.to_string());
                    i += 1;
                }
                let joined = item_parts.join(" ");
                html.push_str(&format!(
                    "  <li>{}</li>\n",
                    rewrite_public_url_html(&render_inline(&joined, repo_path), public_url)
                ));
            }
            html.push_str("</ul>\n");
            continue;
        }

        // Ordered list
        if parse_ordered_item(line).is_some() {
            html.push_str("<ol class=\"doc-list\">\n");
            while i < lines.len() {
                let Some(first) = parse_ordered_item(lines[i]) else {
                    break;
                };
                let mut item_parts = vec![first.to_string()];
                i += 1;
                while i < lines.len() {
                    let next = lines[i];
                    let next_trimmed = next.trim();
                    if next_trimmed.is_empty()
                        || parse_ordered_item(next).is_some()
                        || parse_unordered_item(next).is_some()
                        || parse_heading(next_trimmed).is_some()
                        || next_trimmed.starts_with("```")
                    {
                        break;
                    }
                    item_parts.push(next_trimmed.to_string());
                    i += 1;
                }
                let joined = item_parts.join(" ");
                html.push_str(&format!(
                    "  <li>{}</li>\n",
                    rewrite_public_url_html(&render_inline(&joined, repo_path), public_url)
                ));
            }
            html.push_str("</ol>\n");
            continue;
        }

        // Paragraph
        let mut para_lines = Vec::new();
        while i < lines.len() {
            let cur = lines[i];
            let cur_trimmed = cur.trim();
            if cur_trimmed.is_empty()
                || cur_trimmed.starts_with("```")
                || parse_heading(cur_trimmed).is_some()
                || is_hr(cur_trimmed)
                || cur_trimmed.starts_with("> ")
                || parse_unordered_item(cur).is_some()
                || parse_ordered_item(cur).is_some()
                || (cur_trimmed.contains('|')
                    && i + 1 < lines.len()
                    && is_table_separator(lines[i + 1].trim()))
            {
                break;
            }
            para_lines.push(cur_trimmed);
            i += 1;
        }
        let para = para_lines.join(" ");
        html.push_str(&format!(
            "<p>{}</p>\n",
            rewrite_public_url_html(&render_inline(&para, repo_path), public_url)
        ));
    }

    RenderedMarkdown { title, toc, html }
}

fn parse_fenced_block(lines: &[&str], start: usize) -> (String, Option<String>, String, usize) {
    let opening = lines[start].trim();
    let info = opening.trim_start_matches('`');
    let fence = &opening[..opening.len() - info.len()];
    let (lang, tab_label) = parse_fence_info(info.trim());
    let mut i = start + 1;
    let mut code_lines = Vec::new();
    while i < lines.len() {
        let line = lines[i];
        i += 1;
        let trimmed = line.trim();
        if trimmed.starts_with(fence) && trimmed.trim_start_matches('`').is_empty() {
            break;
        }
        code_lines.push(line);
    }
    (lang, tab_label, code_lines.join("\n"), i)
}

fn parse_fence_info(info: &str) -> (String, Option<String>) {
    if let Some(tab_pos) = info.find("tab=\"") {
        let lang = info[..tab_pos].trim().to_string();
        let after = &info[tab_pos + 5..];
        if let Some(end_quote) = after.find('"') {
            return (lang, Some(after[..end_quote].to_string()));
        }
    }
    (info.trim().to_string(), None)
}

fn render_code_tabs(tabs: &[(String, String, String)], public_url: &str) -> String {
    let first_copy = tabs
        .first()
        .map(|(_, _, code)| rewrite_public_url_plain(code, public_url))
        .unwrap_or_default();

    let mut out = String::new();
    out.push_str("<div class=\"code-block code-tabs\">\n");
    out.push_str("  <div class=\"code-head code-tabs-head\">\n");
    out.push_str("    <div class=\"code-tab-list\" role=\"tablist\">\n");
    for (idx, (_, label, _)) in tabs.iter().enumerate() {
        let selected = if idx == 0 { "true" } else { "false" };
        out.push_str(&format!(
            "      <button type=\"button\" class=\"code-tab\" role=\"tab\" aria-selected=\"{selected}\" data-tab-idx=\"{idx}\">{}</button>\n",
            escape_html(label)
        ));
    }
    out.push_str("    </div>\n");
    out.push_str(&format!(
        "    <button type=\"button\" class=\"copy-btn\" data-copy=\"{}\">Copy</button>\n",
        escape_attr(&first_copy)
    ));
    out.push_str("  </div>\n");
    for (idx, (_, _, code)) in tabs.iter().enumerate() {
        let effective_code = rewrite_public_url_plain(code, public_url);
        let hidden = if idx == 0 { "" } else { " hidden" };
        out.push_str(&format!(
            "  <div class=\"code-tab-panel\" role=\"tabpanel\" data-panel-copy=\"{}\"{hidden}><pre><code>{}</code></pre></div>\n",
            escape_attr(&effective_code),
            escape_html(&effective_code)
        ));
    }
    out.push_str("</div>\n");
    out
}

fn render_arch_diagram(public_url: &str) -> String {
    format!(
        r#"<figure class="arch-diagram" aria-label="Tandem system architecture diagram">
  <div class="arch-row">
    <div class="arch-node">
      <strong>Agent A</strong>
      <span>workspace</span>
    </div>
    <div class="arch-node">
      <strong>Agent B</strong>
      <span>workspace</span>
    </div>
    <div class="arch-node">
      <strong>CI Runner</strong>
      <span>ephemeral checkout</span>
    </div>
  </div>
  <div class="arch-bus arch-bus-top" aria-hidden="true"><span></span><span></span><span></span></div>
  <div class="arch-stem" aria-hidden="true"></div>
  <div class="arch-pill-wrap">
    <span class="arch-pill"><span class="status-dot" aria-hidden="true"></span><span>Tailscale / HTTPS</span></span>
  </div>
  <div class="arch-stem" aria-hidden="true"></div>
  <div class="arch-node arch-node-hub">
    <strong>Tandem Forge</strong>
    <span>auth &middot; catalog &middot; queries &middot; checks</span>
  </div>
  <div class="arch-stem" aria-hidden="true"></div>
  <div class="arch-bus arch-bus-bottom" aria-hidden="true"><span></span><span></span><span></span></div>
  <div class="arch-row">
    <div class="arch-node">
      <strong>Local NVMe Cache</strong>
      <span>disposable &middot; fast reads</span>
    </div>
    <div class="arch-node arch-node-accent">
      <strong>S3 / R2 Bucket</strong>
      <span>durable source of truth</span>
    </div>
    <div class="arch-node arch-node-optional">
      <strong>GitHub (optional)</strong>
      <span>one-way push mirror</span>
    </div>
  </div>
  <figcaption>Served from <code>{}</code>. Replace the host by pointing a fresh cache at the same bucket.</figcaption>
</figure>
"#,
        escape_html(public_url)
    )
}

fn parse_heading(trimmed: &str) -> Option<(usize, &str)> {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if !(1..=4).contains(&hashes) {
        return None;
    }
    let rest = trimmed.get(hashes..)?;
    if !rest.starts_with(' ') {
        return None;
    }
    Some((hashes, rest.trim()))
}

fn is_hr(trimmed: &str) -> bool {
    let compact: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
    compact.len() >= 3 && (compact.chars().all(|c| c == '-') || compact.chars().all(|c| c == '*'))
}

fn is_table_separator(trimmed: &str) -> bool {
    if !trimmed.contains('-') || !trimmed.contains('|') {
        return false;
    }
    trimmed
        .chars()
        .all(|c| matches!(c, '|' | '-' | ':' | ' ' | '\t'))
}

fn split_table_row(trimmed: &str) -> Vec<String> {
    let inner = trimmed.trim_start_matches('|').trim_end_matches('|');
    inner.split('|').map(|c| c.trim().to_string()).collect()
}

fn parse_unordered_item(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))
}

fn parse_ordered_item(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    let digits = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits == 0 {
        return None;
    }
    trimmed.get(digits..)?.strip_prefix(". ")
}

fn strip_inline_markup(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '`' {
            i += 1;
            continue;
        }
        if chars[i] == '*' && i + 1 < chars.len() && chars[i + 1] == '*' {
            i += 2;
            continue;
        }
        if chars[i] == '[' {
            if let Some((label, _href, consumed)) = parse_link_at(&chars[i..]) {
                out.push_str(&strip_inline_markup(&label));
                i += consumed;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn unique_slug(text: &str, counts: &mut HashMap<String, usize>) -> String {
    let mut base = String::new();
    for ch in text.to_lowercase().chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            base.push(ch);
        } else if ch == ' ' {
            base.push('-');
        }
    }
    if base.is_empty() {
        base.push_str("section");
    }
    let count = counts.entry(base.clone()).or_insert(0);
    *count += 1;
    if *count == 1 {
        base
    } else {
        format!("{base}-{}", *count - 1)
    }
}

fn render_inline(input: &str, repo_path: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < chars.len() {
        // Backslash escape
        if chars[i] == '\\' && i + 1 < chars.len() {
            push_escaped_char(&mut out, chars[i + 1]);
            i += 2;
            continue;
        }

        // Inline code span
        if chars[i] == '`' {
            if let Some(end) = chars[i + 1..].iter().position(|&c| c == '`') {
                let code: String = chars[i + 1..i + 1 + end].iter().collect();
                out.push_str("<code>");
                out.push_str(&escape_html(&code));
                out.push_str("</code>");
                i += end + 2;
                continue;
            }
        }

        // Link [label](href)
        if chars[i] == '[' {
            if let Some((label, raw_href, consumed)) = parse_link_at(&chars[i..]) {
                let href = rewrite_doc_link(repo_path, &raw_href);
                let is_external = href.starts_with("http://") || href.starts_with("https://");
                let label_html = render_inline(&label, repo_path);
                if is_external {
                    out.push_str(&format!(
                        "<a href=\"{}\" rel=\"noopener\">{label_html}</a>",
                        escape_attr(&href)
                    ));
                } else {
                    out.push_str(&format!(
                        "<a href=\"{}\">{label_html}</a>",
                        escape_attr(&href)
                    ));
                }
                i += consumed;
                continue;
            }
        }

        // Bold **text**
        if chars[i] == '*' && i + 1 < chars.len() && chars[i + 1] == '*' {
            if let Some(end) = find_double_star(&chars[i + 2..]) {
                let inner: String = chars[i + 2..i + 2 + end].iter().collect();
                out.push_str("<strong>");
                out.push_str(&render_inline(&inner, repo_path));
                out.push_str("</strong>");
                i += end + 4;
                continue;
            }
        }

        // Italic *text*
        if chars[i] == '*'
            && i + 1 < chars.len()
            && !chars[i + 1].is_whitespace()
            && chars[i + 1] != '*'
        {
            if let Some(end) = chars[i + 1..].iter().position(|&c| c == '*') {
                if end > 0 && !chars[i + end].is_whitespace() {
                    let inner: String = chars[i + 1..i + 1 + end].iter().collect();
                    out.push_str("<em>");
                    out.push_str(&render_inline(&inner, repo_path));
                    out.push_str("</em>");
                    i += end + 2;
                    continue;
                }
            }
        }

        push_escaped_char(&mut out, chars[i]);
        i += 1;
    }

    out
}

fn find_double_star(slice: &[char]) -> Option<usize> {
    let mut i = 0;
    while i + 1 < slice.len() {
        if slice[i] == '*' && slice[i + 1] == '*' {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn parse_link_at(slice: &[char]) -> Option<(String, String, usize)> {
    if slice.first().copied() != Some('[') {
        return None;
    }
    let mut depth = 0usize;
    let mut close_bracket = None;
    for (idx, &ch) in slice.iter().enumerate() {
        match ch {
            '[' => depth += 1,
            ']' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    close_bracket = Some(idx);
                    break;
                }
            }
            _ => {}
        }
    }
    let cb = close_bracket?;
    if slice.get(cb + 1).copied() != Some('(') {
        return None;
    }
    let mut paren_depth = 0usize;
    let mut close_paren = None;
    for (offset, &ch) in slice[cb + 1..].iter().enumerate() {
        match ch {
            '(' => paren_depth += 1,
            ')' => {
                paren_depth = paren_depth.saturating_sub(1);
                if paren_depth == 0 {
                    close_paren = Some(cb + 1 + offset);
                    break;
                }
            }
            _ => {}
        }
    }
    let cp = close_paren?;
    let label: String = slice[1..cb].iter().collect();
    let href: String = slice[cb + 2..cp].iter().collect();
    Some((label, href.trim().to_string(), cp + 1))
}

fn rewrite_doc_link(repo_path: &str, raw_href: &str) -> String {
    let trimmed = raw_href.trim();
    if trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
        || trimmed.starts_with("mailto:")
        || trimmed.starts_with('#')
        || trimmed.starts_with('?')
        || trimmed.starts_with("//")
    {
        return trimmed.to_string();
    }

    let (path, suffix) = trimmed.split_at(trimmed.find(['?', '#']).unwrap_or(trimmed.len()));
    let base_dir = if path.starts_with('/') {
        ""
    } else {
        Path::new(repo_path)
            .parent()
            .and_then(Path::to_str)
            .unwrap_or("")
    };
    let normalized = normalize_repo_rel_path(base_dir, path);
    if normalized == "README.md" {
        return format!("/{suffix}");
    }
    if let Some(page) = DOC_PAGES.iter().find(|page| page.repo_path == normalized) {
        return format!("{}{suffix}", page.route);
    }
    if path.starts_with('/') {
        return trimmed.to_string();
    }
    format!("{GITHUB_BLOB_BASE}{normalized}{suffix}")
}

fn normalize_repo_rel_path(base_dir: &str, rel: &str) -> String {
    let mut parts: Vec<&str> = base_dir
        .split('/')
        .filter(|segment| !segment.is_empty() && *segment != ".")
        .collect();
    for segment in rel.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    parts.join("/")
}

fn rewrite_public_url_plain(text: &str, public_url: &str) -> String {
    if public_url == DEFAULT_DISPLAY_URL {
        text.to_string()
    } else {
        text.replace(DEFAULT_DISPLAY_URL, public_url)
    }
}

fn rewrite_public_url_html(html: &str, public_url: &str) -> String {
    if public_url == DEFAULT_DISPLAY_URL {
        html.to_string()
    } else {
        html.replace(DEFAULT_DISPLAY_URL, &escape_html(public_url))
    }
}

pub fn escape_html(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        push_escaped_char(&mut out, ch);
    }
    out
}

fn escape_attr(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\n' => out.push_str("&#10;"),
            '\r' => {}
            other => push_escaped_char(&mut out, other),
        }
    }
    out
}

fn push_escaped_char(out: &mut String, ch: char) {
    match ch {
        '&' => out.push_str("&amp;"),
        '<' => out.push_str("&lt;"),
        '>' => out.push_str("&gt;"),
        '"' => out.push_str("&quot;"),
        '\'' => out.push_str("&#39;"),
        other => out.push(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrites_internal_doc_links_to_on_site_routes() {
        assert_eq!(
            rewrite_doc_link("docs/README.md", "ci.md?plain=1#runner"),
            "/docs/ci?plain=1#runner"
        );
        assert_eq!(
            rewrite_doc_link("docs/README.md", "/docs/images/README.md#build"),
            "/docs/agent-images#build"
        );
        assert_eq!(
            rewrite_doc_link(
                "docs/self-hosting.md",
                "../ARCHITECTURE.md#deployment-shape"
            ),
            "/architecture#deployment-shape"
        );
        assert_eq!(
            rewrite_doc_link("docs/self-hosting.md", "operations.md"),
            "/docs/operations"
        );
        assert_eq!(
            rewrite_doc_link(
                "docs/operations.md",
                "self-hosting.md#configure-tailscale-capability-grants"
            ),
            "/docs/self-hosting#configure-tailscale-capability-grants"
        );
        assert_eq!(
            rewrite_doc_link("docs/images/README.md", "../self-hosting.md"),
            "/docs/self-hosting"
        );
        assert_eq!(
            rewrite_doc_link("docs/images/README.md", "Dockerfile"),
            "https://github.com/laulauland/tandem/blob/main/docs/images/Dockerfile"
        );
        assert_eq!(
            rewrite_doc_link("docs/README.md", "../packages/sdk-ts/README.md"),
            "/docs/sdk"
        );
        assert_eq!(rewrite_doc_link("docs/README.md", "../README.md"), "/");
    }

    #[test]
    fn tabbed_examples_preserve_nested_fences_and_escape_labels_and_copy_text() {
        let markdown = r#"````md tab="<one>"
```sh
    echo "<ok>"
```
````

```sh tab="two"
echo '&'
```

```sh
echo separate
```"#;
        let html = render_markdown(markdown, "docs/ci.md", DEFAULT_DISPLAY_URL).html;
        assert_eq!(html.matches("role=\"tablist\"").count(), 1);
        assert_eq!(html.matches("role=\"tabpanel\"").count(), 2);
        assert!(html.contains(">&lt;one&gt;</button>"));
        assert!(html.contains("data-copy=\"```sh&#10;    echo &quot;&lt;ok&gt;&quot;&#10;```\""));
        assert!(html.contains("data-panel-copy=\"echo &#39;&amp;&#39;\" hidden"));
        assert!(html.contains("<pre><code>echo separate</code></pre>"));
    }

    #[test]
    fn public_url_substitution_keeps_links_http_and_escapes_markup() {
        let page = DocPage {
            markdown: "[site](https://forge.tailnet.ts.net) <script> [bad](javascript:alert(1))",
            ..DOC_PAGES[0]
        };
        let html = render_doc_page(&page, "javascript:alert(2)");
        assert!(!html.contains("href=\"javascript:"));
        assert!(html.contains("&lt;script&gt;"));
    }

    #[test]
    fn renders_all_doc_pages_without_broken_markdown_or_external_doc_bounces() {
        for page in DOC_PAGES {
            let html = render_doc_page(page, "https://forge.example.org");
            assert!(html.contains("<!doctype html>"), "page {}", page.route);
            assert!(
                html.contains("<aside class=\"sidebar\""),
                "page {}",
                page.route
            );
            assert!(
                html.contains("/fonts/ibm-plex-mono-400.woff2"),
                "page {}",
                page.route
            );
            assert!(
                !html.contains("github.com/laulauland/tandem/blob/main/docs/self-hosting.md"),
                "page {} should link on-site for self-hosting",
                page.route
            );
            assert!(
                !html.contains("github.com/laulauland/tandem/blob/main/docs/operations.md"),
                "page {} should link on-site for operations",
                page.route
            );
            assert!(
                !html.contains("github.com/laulauland/tandem/blob/main/ARCHITECTURE.md"),
                "page {} should link on-site for architecture",
                page.route
            );
        }
    }

    #[test]
    fn self_hosting_page_includes_exe_dev_walkthrough_and_substitutes_public_url() {
        let page = find_doc_page("/docs/self-hosting").expect("self-hosting doc page");
        let html = render_doc_page(page, "https://forge.custom.ts.net");
        assert!(html.contains("id=\"host-on-exedev\""));
        assert!(html.contains("ssh exe.dev new"));
        assert!(html.contains("tailscale serve --bg http://127.0.0.1:13013"));
        assert!(html.contains("StateDirectory=tandem"));
        assert!(html.contains("td github setup --server https://forge.custom.ts.net"));
        assert!(html.contains("class=\"toc-branches\""));
        assert!(html.contains("class=\"code-block code-tabs\""));
        for provider in [
            "AWS S3",
            "Cloudflare R2",
            "Tigris",
            "Backblaze B2",
            "S3-compat",
        ] {
            assert!(
                html.contains(provider),
                "missing S3 provider tab {provider}"
            );
        }
    }

    #[test]
    fn architecture_page_replaces_mermaid_with_visual_diagram() {
        let page = find_doc_page("/architecture").expect("architecture doc page");
        let html = render_doc_page(page, "https://forge.example.org");
        assert!(html.contains("class=\"arch-diagram\""));
        assert!(!html.contains("flowchart LR"));
        assert!(html.contains("https://forge.example.org"));
        assert!(html.contains("id=\"deployment-shape\""));
        assert!(html.contains("class=\"data-table\""));
    }

    #[test]
    fn exports_complete_static_site() {
        let dir = tempfile::tempdir().unwrap();
        export_static_site(dir.path(), DEFAULT_DISPLAY_URL).unwrap();
        for rel in [
            "index.html",
            "site.css",
            "install.sh",
            "architecture.html",
            "docs.html",
            "docs/self-hosting.html",
            "docs/ci.html",
            "docs/operations.html",
            "docs/agent-images.html",
            "docs/sdk.html",
            "fonts/ibm-plex-mono-400.woff2",
            "fonts/ibm-plex-mono-500.woff2",
            "fonts/ibm-plex-mono-600.woff2",
        ] {
            assert!(
                dir.path().join(rel).is_file(),
                "missing exported file {rel}"
            );
        }
    }
}
