// MCP stdio server: JSON-RPC 2.0, one compact message per line on stdout.
//
// Reusing cmd_map/cmd_scan/cmd_chat was not possible: they print progress with println!, and on this
// transport stdout *is* the protocol. The library crates carry no print! at all, so every handler here
// goes straight to them and returns data instead of writing to the terminal. Logs stay on stderr.
use std::path::Path;
use std::sync::Arc;

use anyhow::Result;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use repowiki_core::config::Config;
use repowiki_core::models::{ProjectContext, ScanReport};
use repowiki_graph::DependencyGraph;

/// Versions we will agree to. Anything else falls back to the oldest one we implement.
const SUPPORTED_PROTOCOLS: &[&str] = &[
    "2026-07-28",
    "2025-11-25",
    "2025-06-18",
    "2025-03-26",
    "2024-11-05",
    "2024-10-07",
];

pub async fn serve() -> Result<()> {
    let stdin = BufReader::new(tokio::io::stdin());
    let mut lines = stdin.lines();
    let mut stdout = tokio::io::stdout();

    while let Some(line) = lines.next_line().await? {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => {
                respond(&mut stdout, err(None, -32700, "parse error")).await?;
                continue;
            }
        };

        let id = req.get("id").cloned();
        let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("");

        match dispatch(
            method,
            req.get("params").cloned().unwrap_or(Value::Null),
            id.clone(),
        )
        .await
        {
            // A notification expects no reply at all.
            None => {}
            Some(reply) => respond(&mut stdout, reply).await?,
        }
    }
    Ok(())
}

async fn dispatch(method: &str, params: Value, id: Option<Value>) -> Option<Value> {
    match method {
        "initialize" => Some(result(id, initialize(params))),
        "ping" => Some(result(id, json!({}))),
        "tools/list" => Some(result(id, json!({ "tools": tools_spec() }))),
        "tools/call" => {
            let name = params
                .get("name")
                .and_then(|n| n.as_str())
                .unwrap_or("")
                .to_string();
            let args = params.get("arguments").cloned().unwrap_or(json!({}));
            Some(match call_tool(&name, &args).await {
                Ok(text) => result(id, json!({ "content": [{ "type": "text", "text": text }] })),
                Err(e) => result(
                    id,
                    json!({ "content": [{ "type": "text", "text": e.to_string() }], "isError": true }),
                ),
            })
        }
        // Not advertised in capabilities, but a client that probes them should get an empty list
        // rather than a hard error that looks like a broken server.
        "resources/list" => Some(result(id, json!({ "resources": [] }))),
        "resources/templates/list" => Some(result(id, json!({ "resourceTemplates": [] }))),
        "prompts/list" => Some(result(id, json!({ "prompts": [] }))),
        "notifications/initialized" | "notifications/cancelled" => None,
        _ => id.map(|id| err(Some(id), -32601, &format!("method not found: {method}"))),
    }
}

fn initialize(params: Value) -> Value {
    let asked = params
        .get("protocolVersion")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let protocol = if SUPPORTED_PROTOCOLS.contains(&asked) {
        asked
    } else {
        "2025-06-18"
    };
    json!({
        "protocolVersion": protocol,
        "capabilities": { "tools": { "listChanged": false } },
        "serverInfo": {
            "name": "repowiki",
            "version": env!("CARGO_PKG_VERSION"),
        },
        "instructions": "RepoWiki indexes a codebase deterministically (symbols, imports, call graph, \
                         PageRank) and documents it with an LLM. repowiki_map and repowiki_index need no \
                         API key; repowiki_scan and repowiki_chat do.",
    })
}

fn result(id: Option<Value>, res: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": res })
}

fn err(id: Option<Value>, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

async fn respond<W: AsyncWriteExt + Unpin>(w: &mut W, msg: Value) -> Result<()> {
    w.write_all(serde_json::to_string(&msg)?.as_bytes()).await?;
    w.write_all(b"\n").await?;
    w.flush().await?;
    Ok(())
}

fn tools_spec() -> Value {
    json!([
        {
            "name": "repowiki_map",
            "description": "Rank a repository's files by PageRank over its real import graph. Deterministic, no LLM call or API key. Use this to decide what to read first.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Local directory to map" },
                    "top": { "type": "integer", "minimum": 1, "default": 30, "description": "Max entries to return" }
                },
                "required": ["path"]
            }
        },
        {
            "name": "repowiki_index",
            "description": "Pre-index a repository: modules, symbols, imports and call-graph edges, with zero LLM calls. Returns counts and per-module summaries, not the full index.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Local directory to index" }
                },
                "required": ["path"]
            }
        },
        {
            "name": "repowiki_scan",
            "description": "Generate the structured wiki for a repository into an output directory. Needs a configured API key. Long-running: it makes one LLM pass per stage.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Local directory or GitHub URL" },
                    "output": { "type": "string", "description": "Output directory (default: the configured output_dir)" },
                    "format": { "type": "string", "enum": ["markdown", "json", "html"], "default": "markdown" },
                    "language": { "type": "string", "description": "Output language code, e.g. en, zh" },
                    "full": { "type": "boolean", "default": false, "description": "Rebuild every page, ignoring incremental state" },
                    "site": { "type": "boolean", "default": false, "description": "Also write a GitHub Pages loader (markdown only)" }
                },
                "required": ["path"]
            }
        },
        {
            "name": "repowiki_chat",
            "description": "Answer one grounded question about a repository using its TF-IDF index, and return the source chunks the answer came from.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Local directory or GitHub URL" },
                    "question": { "type": "string" },
                    "top_k": { "type": "integer", "minimum": 1, "maximum": 20, "default": 5, "description": "Chunks to retrieve as context" }
                },
                "required": ["path", "question"]
            }
        },
        {
            "name": "repowiki_status",
            "description": "Report the resolved model, language and output directory, and whether an API key is available. The key itself is never returned.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "repowiki_cache_clear",
            "description": "Clear the content-keyed SQLite analysis cache so the next scan re-calls the LLM for everything.",
            "inputSchema": { "type": "object", "properties": {} }
        }
    ])
}

async fn call_tool(name: &str, args: &Value) -> Result<Value> {
    let text = match name {
        "repowiki_map" => tool_map(args).await?,
        "repowiki_index" => tool_index(args).await?,
        "repowiki_scan" => tool_scan(args).await?,
        "repowiki_chat" => tool_chat(args).await?,
        "repowiki_status" => tool_status().await?,
        "repowiki_cache_clear" => tool_cache_clear().await?,
        other => return Err(anyhow::anyhow!("unknown tool: {other}")),
    };
    Ok(json!(text))
}

/// ingest_local canonicalizes, and on Windows that yields `\\?\C:\...`. Valid to the OS, but it reads
/// as a defect to anything downstream that echoes the path back to a person or a git invocation.
fn display_path(p: &Path) -> String {
    let s = p.to_string_lossy().into_owned();
    match s.strip_prefix(r"\\?\") {
        Some(stripped) => stripped.to_string(),
        None => s,
    }
}

/// Shared by every tool that takes a local `path`.
fn local_dir(args: &Value) -> Result<std::path::PathBuf> {
    let raw = args
        .get("path")
        .and_then(|p| p.as_str())
        .ok_or_else(|| anyhow::anyhow!("`path` is required"))?;
    if raw.starts_with("http") || repowiki_ingest::parse_git_url(raw).is_some() {
        return Err(anyhow::anyhow!(
            "this tool works on local directories only, not URLs"
        ));
    }
    let p = Path::new(raw);
    if !p.is_dir() {
        return Err(anyhow::anyhow!("no such directory: {raw}"));
    }
    Ok(p.to_path_buf())
}

fn need_key(cfg: &Config) -> Result<()> {
    if cfg.api_key.is_empty() {
        return Err(anyhow::anyhow!(
            "no API key configured. Run `repowiki config set api_key YOUR_KEY`, or set \
             DEEPSEEK_API_KEY / OPENAI_API_KEY / ANTHROPIC_API_KEY. repowiki_map and repowiki_index work without one."
        ));
    }
    Ok(())
}

async fn tool_map(args: &Value) -> Result<String> {
    let dir = local_dir(args)?;
    let top = args
        .get("top")
        .and_then(|t| t.as_u64())
        .unwrap_or(30)
        .max(1) as usize;

    let mut report = ScanReport::default();
    let files =
        repowiki_scanner::scan_directory(&dir, 200 * 1024, 1000, 2, Some(&mut report), &[])?;
    let project = ProjectContext {
        name: dir.to_string_lossy().into_owned(),
        root: dir.to_string_lossy().into_owned(),
        files: files.clone(),
        file_tree: String::new(),
        coverage: Some(report.clone()),
    };
    let ranked = DependencyGraph::build_from_project(&project).rank_files();

    let peak = ranked
        .first()
        .map(|(_, s)| *s)
        .filter(|s| *s > 0.0)
        .unwrap_or(1.0);
    let entries: Vec<_> = ranked
        .iter()
        .take(top)
        .enumerate()
        .map(|(i, (p, score))| {
            let file = files.iter().find(|f| f.path == *p);
            json!({
                "rank": i + 1,
                "path": p.replace('\\', "/"),
                "score": (*score / peak * 1000.0).round() / 1000.0,
                "language": file.map(|f| &f.language),
                "lines": file.map(|f| f.lines).unwrap_or(0),
            })
        })
        .collect();

    Ok(serde_json::to_string_pretty(&json!({
        "root": display_path(&dir),
        "file_count": files.len(),
        "scores_normalized_to_top_file": true,
        "entries": entries,
        "partial_coverage": if report.partial() { Some(report.summary_line()) } else { None },
    }))?)
}

async fn tool_index(args: &Value) -> Result<String> {
    use repowiki_cache::Cache;
    use repowiki_index::build_index;

    let dir = local_dir(args)?;
    let cfg = Config::load();
    let project = repowiki_ingest::ingest_local(&dir, cfg.max_file_size, cfg.max_files, &[])?;
    let cache = Cache::open(None)?;
    let key_prefix = format!("{}:{}", cfg.model, cfg.language);
    let index = build_index(&project.files, &cache, &key_prefix);

    let modules: Vec<_> = index
        .modules
        .iter()
        .map(|m| {
            json!({
                "name": m.name,
                "files": m.files.len(),
                "total_symbols": m.total_symbols,
                "total_complexity": m.total_complexity,
                "internal_edges": m.internal_edges.len(),
                "external_deps": m.external_deps.len(),
            })
        })
        .collect();

    Ok(serde_json::to_string_pretty(&json!({
        "root": display_path(Path::new(&project.root)),
        "files": project.files.len(),
        "modules": index.modules.len(),
        "total_symbols": index.modules.iter().map(|m| m.total_symbols).sum::<usize>(),
        "call_edges": index.call_graph.len(),
        "distinct_indexed_symbols": index.symbol_index.len(),
        "per_module": modules,
    }))?)
}

async fn tool_scan(args: &Value) -> Result<String> {
    use repowiki_analyzer::Analyzer;
    use repowiki_cache::Cache;
    use repowiki_llm::client::LLMClient;
    use repowiki_wiki::WikiBuilder;

    let raw = args
        .get("path")
        .and_then(|p| p.as_str())
        .ok_or_else(|| anyhow::anyhow!("`path` is required"))?;
    let is_url = raw.starts_with("http") || repowiki_ingest::parse_git_url(raw).is_some();
    if !is_url && !Path::new(raw).is_dir() {
        return Err(anyhow::anyhow!("no such directory: {raw}"));
    }

    let mut cfg = Config::load();
    if let Some(l) = args.get("language").and_then(|l| l.as_str()) {
        cfg.language = l.to_string();
    }
    if let Some(o) = args.get("output").and_then(|o| o.as_str()) {
        cfg.output_dir = o.to_string();
    }
    let format = args
        .get("format")
        .and_then(|f| f.as_str())
        .unwrap_or("markdown");
    let full = args.get("full").and_then(|f| f.as_bool()).unwrap_or(false);
    let site = args.get("site").and_then(|f| f.as_bool()).unwrap_or(false);
    need_key(&cfg)?;

    // The output dir itself must not be re-ingested, or a re-scan feeds last run's pages to the LLM.
    let exclude_dirs: Vec<String> = Path::new(&cfg.output_dir)
        .components()
        .filter_map(|c| c.as_os_str().to_str())
        .filter(|s| *s != "." && *s != "..")
        .take(1)
        .map(|s| s.to_string())
        .collect();

    let project = if is_url {
        repowiki_ingest::ingest_github(raw, cfg.max_file_size, cfg.max_files, false, &exclude_dirs)
            .map_err(|e| anyhow::anyhow!(e))?
    } else {
        repowiki_ingest::ingest_local(raw, cfg.max_file_size, cfg.max_files, &exclude_dirs)?
    };

    let llm = LLMClient::new(&cfg.model, &cfg.api_key, &cfg.api_base);
    let cache = Cache::open(None)?;
    let mut analyzer = Analyzer::new(
        llm.clone(),
        cache.clone(),
        &cfg.language,
        cfg.concurrency as usize,
    );
    // analyze() takes a private ProgressFn; passing None needs the concrete type spelled out.
    let wiki_data = analyzer
        .analyze(&project, None::<Arc<dyn Fn(&str) + Send + Sync>>)
        .await;

    let graph = DependencyGraph::build_from_project(&project);
    let wiki = WikiBuilder.build(&project, &wiki_data, &graph);

    let out = std::path::PathBuf::from(&cfg.output_dir);
    match format {
        "json" => {
            repowiki_export::export_json(&wiki, &out);
        }
        "html" => {
            repowiki_export::export_html(&wiki, &out);
        }
        _ => {
            repowiki_export::export_markdown(
                &wiki,
                &out,
                Some(&analyzer.cache_keys),
                &cfg.model,
                &cfg.language,
                full,
                false,
            );
            if site {
                repowiki_export::write_site_loader(&cfg.output_dir, &wiki.project_name)?;
            }
        }
    }

    let pages: Vec<String> = std::fs::read_dir(&out)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter(|e| e.path().is_file())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .take(200)
                .collect()
        })
        .unwrap_or_default();

    Ok(serde_json::to_string_pretty(&json!({
        "project": wiki.project_name,
        "output_dir": cfg.output_dir,
        "format": format,
        "files_indexed": project.files.len(),
        "modules_documented": wiki_data.modules.len(),
        "pages_written": pages,
        "tokens": {
            "input": llm.total_input_tokens(),
            "output": llm.total_output_tokens(),
            "cost_usd": (llm.total_cost() * 1e4).round() / 1e4,
        },
    }))?)
}

async fn tool_chat(args: &Value) -> Result<String> {
    use repowiki_llm::client::{ChatMessage, LLMClient};
    use repowiki_llm::prompts::build_chat_prompt;
    use repowiki_rag::{format_context, load_or_build_index};

    let raw = args
        .get("path")
        .and_then(|p| p.as_str())
        .ok_or_else(|| anyhow::anyhow!("`path` is required"))?;
    let question = args
        .get("question")
        .and_then(|q| q.as_str())
        .filter(|q| !q.trim().is_empty())
        .ok_or_else(|| anyhow::anyhow!("`question` is required"))?;
    let top_k = args
        .get("top_k")
        .and_then(|k| k.as_u64())
        .unwrap_or(5)
        .clamp(1, 20) as usize;

    let cfg = Config::load();
    need_key(&cfg)?;

    let is_url = raw.starts_with("http") || repowiki_ingest::parse_git_url(raw).is_some();
    let project = if is_url {
        repowiki_ingest::ingest_github(raw, cfg.max_file_size, cfg.max_files, false, &[])
            .map_err(|e| anyhow::anyhow!(e))?
    } else {
        if !Path::new(raw).is_dir() {
            return Err(anyhow::anyhow!("no such directory: {raw}"));
        }
        repowiki_ingest::ingest_local(raw, cfg.max_file_size, cfg.max_files, &[])?
    };

    let (rag, from_cache) = load_or_build_index(&project, None);
    if rag.chunks.is_empty() {
        return Err(anyhow::anyhow!("no readable source found to answer from"));
    }

    let chunks = rag.retrieve(question, top_k);
    // A typed empty history: `&[]` alone leaves the element type to never-type fallback.
    let history: Vec<ChatMessage> = Vec::new();
    let messages = build_chat_prompt(question, &format_context(&chunks), &cfg.language, &history);
    let llm = LLMClient::new(&cfg.model, &cfg.api_key, &cfg.api_base);
    let answer = llm.complete(&messages, 0.3, 2048).await?;

    let sources: Vec<_> = chunks
        .iter()
        .map(|c| {
            json!({
                "file": c.file_path.replace('\\', "/"),
                "lines": [c.line_start, c.line_end],
                "score": (c.score * 1000.0).round() / 1000.0,
            })
        })
        .collect();

    Ok(serde_json::to_string_pretty(&json!({
        "answer": answer,
        "model": cfg.model,
        "index_from_cache": from_cache,
        "chunks_available": rag.chunks.len(),
        "sources": sources,
    }))?)
}

async fn tool_status() -> Result<String> {
    let cfg = Config::load();
    Ok(serde_json::to_string_pretty(&json!({
        "version": env!("CARGO_PKG_VERSION"),
        "model": cfg.model,
        "language": cfg.language,
        "output_dir": cfg.output_dir,
        "api_base": cfg.api_base,
        // Presence only: an MCP response goes to a model, so the key itself must never be echoed.
        "api_key_configured": !cfg.api_key.is_empty(),
        "max_file_size": cfg.max_file_size,
        "max_files": cfg.max_files,
        "concurrency": cfg.concurrency,
    }))?)
}

async fn tool_cache_clear() -> Result<String> {
    use repowiki_cache::Cache;

    let cache = Cache::open(None)?;
    let count = cache.clear()?;
    Ok(serde_json::to_string_pretty(
        &json!({ "cleared_entries": count }),
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_advertised_tool_has_a_handler() {
        // A tool listed without a match arm answers tools/call with "unknown tool", so the two
        // lists have to be kept in step. This is the only guard that they are.
        let spec = tools_spec();
        let tools = spec.as_array().expect("tools must be an array");
        assert_eq!(tools.len(), 6);
        for t in tools {
            let name = t["name"].as_str().expect("each tool needs a name");
            assert!(
                matches!(
                    name,
                    "repowiki_map"
                        | "repowiki_index"
                        | "repowiki_scan"
                        | "repowiki_chat"
                        | "repowiki_status"
                        | "repowiki_cache_clear"
                ),
                "tool {name} is advertised but call_tool cannot run it"
            );
            assert!(t["description"].as_str().is_some_and(|d| !d.is_empty()));
            assert_eq!(t["inputSchema"]["type"], "object");
        }
    }

    #[tokio::test]
    async fn initialize_negotiates_a_supported_protocol() {
        let reply = dispatch(
            "initialize",
            json!({ "protocolVersion": "2025-06-18" }),
            Some(json!(1)),
        )
        .await
        .expect("initialize must be answered");
        assert_eq!(reply["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(reply["result"]["serverInfo"]["name"], "repowiki");
        assert!(reply["result"]["capabilities"]["tools"].is_object());

        // An unknown version must fall back, never echo something we do not implement.
        let odd = dispatch(
            "initialize",
            json!({ "protocolVersion": "1999-01-01" }),
            Some(json!(2)),
        )
        .await
        .expect("initialize must be answered");
        assert_eq!(odd["result"]["protocolVersion"], "2025-06-18");
    }

    #[tokio::test]
    async fn notifications_get_no_reply() {
        assert!(
            dispatch("notifications/initialized", json!({}), Some(json!(3)))
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn unknown_method_is_a_json_rpc_error_when_it_has_an_id() {
        let reply = dispatch("tools/nope", json!({}), Some(json!(4)))
            .await
            .expect("a request with an id must be answered");
        assert_eq!(reply["error"]["code"], -32601);
        assert_eq!(reply["id"], json!(4));
    }

    #[tokio::test]
    async fn map_and_index_reject_urls_and_missing_dirs() {
        // These two are the keyless tools, so a bad path is the failure an agent actually hits.
        let url = call_tool("repowiki_map", &json!({ "path": "https://github.com/a/b" })).await;
        assert!(url.is_err(), "map must refuse a URL");

        let missing = call_tool(
            "repowiki_index",
            &json!({ "path": "Z:/definitely/not/here" }),
        )
        .await;
        assert!(
            missing.is_err(),
            "index must refuse a non-existent directory"
        );
    }

    #[test]
    fn display_path_drops_the_windows_extended_prefix() {
        assert_eq!(
            display_path(Path::new(r"\\?\C:\work\repo")),
            "C:\\work\\repo"
        );
        // A path that never went through canonicalize must pass through untouched.
        assert_eq!(display_path(Path::new("./crates/cli")), "./crates/cli");
        assert_eq!(display_path(Path::new("/srv/repo")), "/srv/repo");
    }

    #[tokio::test]
    async fn status_reports_key_presence_without_the_key() {
        let text = tool_status().await.expect("status needs no path");
        let v: Value = serde_json::from_str(&text).expect("status must be JSON");
        assert!(v["api_key_configured"].is_boolean());
        // The literal secret must not appear anywhere in the response body.
        let cfg = Config::load();
        if !cfg.api_key.is_empty() {
            assert!(!text.contains(&cfg.api_key), "status leaked the API key");
        }
    }
}
