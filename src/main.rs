//! smartpad: a tiny MCP server that gives coding agents a shared, repo-portable
//! scratchpad for specs and design threads.
//!
//! Storage model: a plain `.agents/` directory at the repo root, committed to
//! git so it travels with the repo. This server owns *structure and
//! discoverability*, not storage — agents read and write files with their own
//! file tools. The tools here enforce naming conventions, provide an overview
//! for fresh sessions, and give append-only semantics for collaboration
//! threads.

use std::path::{Path, PathBuf};

use anyhow::Result;
use rmcp::{
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::*,
    schemars,
    service::RequestContext,
    tool, tool_handler, tool_router,
    transport::stdio,
    ErrorData as McpError, RoleServer, ServerHandler, ServiceExt,
};
use serde_json::json;

// ---------- repo root discovery ----------

/// Walk up from `start` looking for a directory containing `.git` or an
/// existing `.agents/`. Falls back to `start` if none is found.
fn find_repo_root(start: &Path) -> PathBuf {
    let mut cur: &Path = start;
    loop {
        if cur.join(".git").exists() || cur.join(".agents").is_dir() {
            return cur.to_path_buf();
        }
        match cur.parent() {
            Some(p) => cur = p,
            None => return start.to_path_buf(),
        }
    }
}

fn agent_dir() -> PathBuf {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    find_repo_root(&cwd).join(".agents")
}

fn specs_dir() -> PathBuf {
    agent_dir().join("specs")
}

fn threads_dir() -> PathBuf {
    agent_dir().join("threads")
}

fn templates_dir() -> PathBuf {
    agent_dir().join("templates")
}

// ---------- templates ----------

/// Built-in templates, embedded in the binary at compile time. User templates
/// under `.agents/templates/<name>.md` override these by name.
const BUILTIN_TEMPLATES: &[(&str, &str)] = &[
    ("spec", include_str!("templates/spec.md")),
    ("design", include_str!("templates/design.md")),
    ("adr", include_str!("templates/adr.md")),
    ("rfc", include_str!("templates/rfc.md")),
    ("notes", include_str!("templates/notes.md")),
];

#[derive(Debug)]
struct TemplateSource {
    name: String,
    body: String,
    source: &'static str, // "builtin" or "user"
}

fn find_template(name: &str) -> Option<TemplateSource> {
    // user template wins
    let user_path = templates_dir().join(format!("{}.md", name));
    if let Ok(body) = std::fs::read_to_string(&user_path) {
        return Some(TemplateSource {
            name: name.to_string(),
            body,
            source: "user",
        });
    }
    BUILTIN_TEMPLATES
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(n, b)| TemplateSource {
            name: n.to_string(),
            body: (*b).to_string(),
            source: "builtin",
        })
}

fn list_all_templates() -> Vec<(String, &'static str)> {
    let mut out: Vec<(String, &'static str)> = Vec::new();
    let mut user_names: Vec<String> = Vec::new();

    if let Ok(rd) = std::fs::read_dir(templates_dir()) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().and_then(|s| s.to_str()) != Some("md") {
                continue;
            }
            if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                user_names.push(stem.to_string());
                out.push((stem.to_string(), "user"));
            }
        }
    }
    for (n, _) in BUILTIN_TEMPLATES {
        if !user_names.iter().any(|u| u == n) {
            out.push((n.to_string(), "builtin"));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn render_template(body: &str, vars: &[(&str, &str)]) -> String {
    let mut out = body.to_string();
    for (k, v) in vars {
        out = out.replace(&format!("{{{{{}}}}}", k), v);
    }
    out
}

fn ensure_dir(p: &Path) -> std::io::Result<()> {
    if !p.exists() {
        std::fs::create_dir_all(p)?;
    }
    Ok(())
}

// ---------- helpers ----------

fn slugify(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut last_dash = false;
    for c in input.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "untitled".into()
    } else {
        out
    }
}

fn today() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

fn now_iso() -> String {
    chrono::Local::now()
        .format("%Y-%m-%dT%H:%M:%S%:z")
        .to_string()
}

/// Extract a title from markdown frontmatter or first H1.
fn extract_title(body: &str) -> Option<String> {
    let mut lines = body.lines();
    if let Some(first) = lines.next() {
        if first.trim() == "---" {
            for line in lines.by_ref() {
                if line.trim() == "---" {
                    break;
                }
                if let Some(rest) = line.strip_prefix("title:") {
                    return Some(rest.trim().trim_matches('"').to_string());
                }
            }
        }
    }
    for line in body.lines() {
        if let Some(rest) = line.strip_prefix("# ") {
            return Some(rest.trim().to_string());
        }
    }
    None
}

fn extract_status(body: &str) -> Option<String> {
    let mut lines = body.lines();
    if lines.next()?.trim() != "---" {
        return None;
    }
    for line in lines {
        if line.trim() == "---" {
            break;
        }
        if let Some(rest) = line.strip_prefix("status:") {
            return Some(rest.trim().trim_matches('"').to_string());
        }
    }
    None
}

fn err(msg: impl Into<String>) -> McpError {
    McpError::internal_error(msg.into(), None)
}

// ---------- tool params ----------

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct NewSpecArgs {
    /// Short human name for the spec, e.g. "auth flow". Will be slugified.
    pub name: String,
    /// Optional longer title used in frontmatter. Defaults to `name`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Template to scaffold from. Built-in: "spec" (default), "design", "adr",
    /// "rfc", "notes". A file at `.agents/templates/<name>.md` overrides the
    /// built-in with the same name. Use `list_templates` to see what's
    /// available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<String>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct NewThreadArgs {
    /// Short human name for the thread, e.g. "auth flow critique". Slugified.
    pub name: String,
    /// One-line topic describing what the thread is about.
    pub topic: String,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct AppendThreadArgs {
    /// Thread name or filename (with or without .md). Slugified for lookup.
    pub name: String,
    /// Who is posting — typically the agent's name or role.
    pub author: String,
    /// The content of this turn. Markdown allowed.
    pub body: String,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct SearchArgs {
    /// Substring to search for (case-insensitive). Not a regex.
    pub query: String,
}

// ---------- server ----------

#[derive(Clone)]
pub struct Smartpad {
    // Populated and read by the `#[tool_router]` / `#[tool_handler]` macros at
    // runtime; clippy can't see that use so we allow the "unused field" lint.
    #[allow(dead_code)]
    tool_router: ToolRouter<Smartpad>,
}

impl Default for Smartpad {
    fn default() -> Self {
        Self::new()
    }
}

#[tool_router]
impl Smartpad {
    pub fn new() -> Self {
        Self {
            tool_router: Self::tool_router(),
        }
    }

    #[tool(
        description = "Show a summary of the .agents/ scratchpad in this repo: \
        counts of specs and threads, and their names. Call this first when \
        joining a new project to discover what prior agents have written."
    )]
    async fn overview(&self) -> Result<CallToolResult, McpError> {
        let root = agent_dir();
        if !root.exists() {
            return Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                "No scratchpad yet. .agents/ will be created at {} on first \
                 new_spec / new_thread call. Suggested layout:\n\
                   .agents/specs/     — design docs, specs, RFCs\n\
                   .agents/threads/   — append-only collaboration logs",
                root.display()
            ))]));
        }

        let specs = list_dir_md(&specs_dir());
        let threads = list_dir_md(&threads_dir());

        let mut out = String::new();
        out.push_str(&format!("Scratchpad: {}\n\n", root.display()));

        out.push_str(&format!("Specs ({}):\n", specs.len()));
        if specs.is_empty() {
            out.push_str("  (none)\n");
        } else {
            for entry in &specs {
                let title = read_title(&entry.path).unwrap_or_else(|| entry.name.clone());
                let status = read_status(&entry.path)
                    .map(|s| format!(" [{}]", s))
                    .unwrap_or_default();
                out.push_str(&format!("  - {}{}  ({})\n", title, status, entry.name));
            }
        }

        out.push_str(&format!("\nThreads ({}):\n", threads.len()));
        if threads.is_empty() {
            out.push_str("  (none)\n");
        } else {
            for entry in &threads {
                let title = read_title(&entry.path).unwrap_or_else(|| entry.name.clone());
                out.push_str(&format!("  - {}  ({})\n", title, entry.name));
            }
        }

        Ok(CallToolResult::success(vec![ContentBlock::text(out)]))
    }

    #[tool(description = "List specs in .agents/specs/ with titles, status, and file paths.")]
    async fn list_specs(&self) -> Result<CallToolResult, McpError> {
        let entries = list_dir_md(&specs_dir());
        let items: Vec<_> = entries
            .into_iter()
            .map(|e| {
                serde_json::json!({
                    "file": e.name,
                    "path": e.path.display().to_string(),
                    "title": read_title(&e.path),
                    "status": read_status(&e.path),
                })
            })
            .collect();
        Ok(CallToolResult::success(vec![ContentBlock::text(
            serde_json::to_string_pretty(&items).unwrap_or_default(),
        )]))
    }

    #[tool(
        description = "List collaboration threads in .agents/threads/ with topics and file paths."
    )]
    async fn list_threads(&self) -> Result<CallToolResult, McpError> {
        let entries = list_dir_md(&threads_dir());
        let items: Vec<_> = entries
            .into_iter()
            .map(|e| {
                serde_json::json!({
                    "file": e.name,
                    "path": e.path.display().to_string(),
                    "topic": read_title(&e.path),
                })
            })
            .collect();
        Ok(CallToolResult::success(vec![ContentBlock::text(
            serde_json::to_string_pretty(&items).unwrap_or_default(),
        )]))
    }

    #[tool(
        description = "Create a new spec scaffold at .agents/specs/YYYY-MM-DD-<slug>.md \
        using a template (default: \"spec\"; also built-in: \"design\", \"adr\", \
        \"rfc\", \"notes\"). Templates are markdown files with {{title}}, {{name}}, \
        {{slug}}, {{created}}, {{date}} placeholders. User templates in \
        .agents/templates/<name>.md override built-ins. Refuses to overwrite an \
        existing file. Edit the result with your own file tools."
    )]
    async fn new_spec(
        &self,
        Parameters(args): Parameters<NewSpecArgs>,
    ) -> Result<CallToolResult, McpError> {
        ensure_dir(&specs_dir()).map_err(|e| err(e.to_string()))?;
        let slug = slugify(&args.name);
        let title = args.title.unwrap_or_else(|| args.name.clone());
        let template_name = args.template.as_deref().unwrap_or("spec");

        let tmpl = find_template(template_name).ok_or_else(|| {
            let available: Vec<String> = list_all_templates()
                .into_iter()
                .map(|(n, s)| format!("{} ({})", n, s))
                .collect();
            err(format!(
                "unknown template {:?}. available: {}",
                template_name,
                available.join(", ")
            ))
        })?;

        let filename = format!("{}-{}.md", today(), slug);
        let path = specs_dir().join(&filename);
        if path.exists() {
            return Err(err(format!(
                "refusing to overwrite existing file: {}",
                path.display()
            )));
        }

        let created = now_iso();
        let date = today();
        let body = render_template(
            &tmpl.body,
            &[
                ("title", title.as_str()),
                ("name", args.name.as_str()),
                ("slug", slug.as_str()),
                ("created", created.as_str()),
                ("date", date.as_str()),
            ],
        );

        std::fs::write(&path, body).map_err(|e| err(e.to_string()))?;
        Ok(CallToolResult::success(vec![ContentBlock::text(format!(
            "created {} (template: {} [{}])\nedit with your file tools; update the `status:` frontmatter as it evolves",
            path.display(),
            tmpl.name,
            tmpl.source,
        ))]))
    }

    #[tool(
        description = "List available templates for `new_spec`. Shows built-in \
        templates and any user templates found in .agents/templates/*.md. User \
        templates with the same name override built-ins."
    )]
    async fn list_templates(&self) -> Result<CallToolResult, McpError> {
        let templates = list_all_templates();
        let items: Vec<_> = templates
            .into_iter()
            .map(|(name, source)| {
                serde_json::json!({
                    "name": name,
                    "source": source,
                })
            })
            .collect();
        let hint = "\n\nTo customize a template, drop a file at .agents/templates/<name>.md. \
                    Placeholders: {{title}}, {{name}}, {{slug}}, {{created}}, {{date}}.";
        Ok(CallToolResult::success(vec![ContentBlock::text(format!(
            "{}{}",
            serde_json::to_string_pretty(&items).unwrap_or_default(),
            hint
        ))]))
    }

    #[tool(
        description = "Create a new collaboration thread at .agents/threads/<slug>.md \
        with a topic header. Use append_thread to add turns; do not edit the file \
        directly — turn ordering matters."
    )]
    async fn new_thread(
        &self,
        Parameters(args): Parameters<NewThreadArgs>,
    ) -> Result<CallToolResult, McpError> {
        ensure_dir(&threads_dir()).map_err(|e| err(e.to_string()))?;
        let slug = slugify(&args.name);
        let filename = format!("{}.md", slug);
        let path = threads_dir().join(&filename);
        if path.exists() {
            return Err(err(format!("thread already exists: {}", path.display())));
        }
        let body = format!(
            "---\n\
             title: \"{topic}\"\n\
             kind: thread\n\
             created: {created}\n\
             ---\n\n\
             # {topic}\n\n\
             _Append-only. Use the `append_thread` tool to add turns._\n",
            topic = args.topic,
            created = now_iso(),
        );
        std::fs::write(&path, body).map_err(|e| err(e.to_string()))?;
        Ok(CallToolResult::success(vec![ContentBlock::text(format!(
            "created {}",
            path.display()
        ))]))
    }

    #[tool(
        description = "Append a turn to a collaboration thread. This is the only \
        safe way to update a thread — it enforces append-only semantics so \
        parallel agents cannot clobber each other's turns. Creates the thread \
        if it does not exist."
    )]
    async fn append_thread(
        &self,
        Parameters(args): Parameters<AppendThreadArgs>,
    ) -> Result<CallToolResult, McpError> {
        ensure_dir(&threads_dir()).map_err(|e| err(e.to_string()))?;
        let slug = slugify(args.name.trim_end_matches(".md"));
        let path = threads_dir().join(format!("{}.md", slug));

        if !path.exists() {
            let header = format!(
                "---\n\
                 title: \"{slug}\"\n\
                 kind: thread\n\
                 created: {created}\n\
                 ---\n\n\
                 # {slug}\n\n",
                slug = slug,
                created = now_iso(),
            );
            std::fs::write(&path, header).map_err(|e| err(e.to_string()))?;
        }

        let turn = format!(
            "\n---\n\n**{author}** — {ts}\n\n{body}\n",
            author = args.author.trim(),
            ts = now_iso(),
            body = args.body.trim_end(),
        );

        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .map_err(|e| err(e.to_string()))?;
        f.write_all(turn.as_bytes())
            .map_err(|e| err(e.to_string()))?;

        Ok(CallToolResult::success(vec![ContentBlock::text(format!(
            "appended to {}",
            path.display()
        ))]))
    }

    #[tool(
        description = "Case-insensitive substring search across all .agents/ markdown files. \
        Returns matching file paths with the line number and matched line."
    )]
    async fn search(
        &self,
        Parameters(args): Parameters<SearchArgs>,
    ) -> Result<CallToolResult, McpError> {
        let root = agent_dir();
        if !root.exists() {
            return Ok(CallToolResult::success(vec![ContentBlock::text(
                "no .agents/ directory yet",
            )]));
        }
        let needle = args.query.to_lowercase();
        let mut hits: Vec<String> = Vec::new();
        for entry in walkdir::WalkDir::new(&root)
            .into_iter()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_file())
            .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("md"))
        {
            let path = entry.path();
            let Ok(content) = std::fs::read_to_string(path) else {
                continue;
            };
            for (i, line) in content.lines().enumerate() {
                if line.to_lowercase().contains(&needle) {
                    hits.push(format!("{}:{}: {}", path.display(), i + 1, line.trim()));
                    if hits.len() >= 200 {
                        break;
                    }
                }
            }
            if hits.len() >= 200 {
                break;
            }
        }
        let text = if hits.is_empty() {
            format!("no matches for {:?}", args.query)
        } else {
            hits.join("\n")
        };
        Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
    }
}

#[tool_handler]
impl ServerHandler for Smartpad {
    fn get_info(&self) -> ServerInfo {
        ServerInfo::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_resources()
                .build(),
        )
        .with_server_info(Implementation::from_build_env())
        .with_instructions(
            "smartpad — a shared scratchpad for coding agents, stored under \
             .agents/ at the repo root and committed to git so it travels with \
             the repo.\n\n\
             Every markdown file under .agents/ is exposed as an MCP resource \
             (URI: smartpad:///<relative-path>) so clients can enumerate and \
             read them directly. Editing goes through your normal file tools \
             or through append_thread for threads.\n\n\
             Workflow:\n\
             1. Call `overview` (or read resources) at the start of a session \
                to see what prior agents have written.\n\
             2. Use `new_spec` to scaffold a design doc, then edit the file \
                with your normal file tools.\n\
             3. Use `new_thread` + `append_thread` for multi-agent back-and-forth \
                critiques. Never edit thread files directly — always append."
                .to_string(),
        )
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, McpError> {
        let root = agent_dir();
        let mut resources: Vec<Resource> = Vec::new();
        if !root.exists() {
            return Ok(ListResourcesResult {
                resources,
                ..Default::default()
            });
        }
        for entry in walkdir::WalkDir::new(&root)
            .into_iter()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_file())
            .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("md"))
        {
            let path = entry.path();
            let Ok(rel) = path.strip_prefix(&root) else {
                continue;
            };
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            let uri = format!("smartpad:///{}", rel_str);
            let name = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(&rel_str)
                .to_string();

            let mut res = Resource::new(uri, name);
            res.description = build_description(path);
            res.mime_type = Some("text/markdown".to_string());
            resources.push(res);
        }
        resources.sort_by(|a, b| a.uri.cmp(&b.uri));
        Ok(ListResourcesResult {
            resources,
            ..Default::default()
        })
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, McpError> {
        let uri = request.uri.clone();
        let rel = uri.strip_prefix("smartpad:///").ok_or_else(|| {
            McpError::resource_not_found(
                "unsupported uri scheme",
                Some(json!({ "uri": uri.clone() })),
            )
        })?;

        // Reject path traversal.
        if rel.contains("..") || rel.starts_with('/') {
            return Err(McpError::resource_not_found(
                "invalid resource path",
                Some(json!({ "uri": uri })),
            ));
        }

        let path = agent_dir().join(rel);
        let content = std::fs::read_to_string(&path).map_err(|_| {
            McpError::resource_not_found("resource not found", Some(json!({ "uri": uri.clone() })))
        })?;

        Ok(ReadResourceResult::new(vec![ResourceContents::text(content, uri)]).into())
    }

    async fn list_resource_templates(
        &self,
        _request: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, McpError> {
        Ok(ListResourceTemplatesResult::default())
    }
}

/// Build a resource description from frontmatter — includes status when present
/// so clients can distinguish drafts, accepted specs, etc. at a glance.
fn build_description(path: &Path) -> Option<String> {
    let title = read_title(path)?;
    match read_status(path) {
        Some(status) => Some(format!("{} [{}]", title, status)),
        None => Some(title),
    }
}

// ---------- listing helpers ----------

struct Entry {
    name: String,
    path: PathBuf,
}

fn list_dir_md(dir: &Path) -> Vec<Entry> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(dir) else {
        return out;
    };
    for e in rd.flatten() {
        let path = e.path();
        if path.extension().and_then(|s| s.to_str()) != Some("md") {
            continue;
        }
        let Some(name) = path
            .file_name()
            .and_then(|s| s.to_str())
            .map(str::to_string)
        else {
            continue;
        };
        out.push(Entry { name, path });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

fn read_title(path: &Path) -> Option<String> {
    let body = std::fs::read_to_string(path).ok()?;
    extract_title(&body)
}

fn read_status(path: &Path) -> Option<String> {
    let body = std::fs::read_to_string(path).ok()?;
    extract_status(&body)
}

// ---------- main ----------

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    // Logs to stderr so they don't corrupt the stdio JSON-RPC stream.
    // Kept minimal: no tracing_subscriber dependency.
    let service = Smartpad::new().serve(stdio()).await?;
    service.waiting().await?;
    Ok(())
}
