//! MCP-Server (Model Context Protocol, Streamable HTTP, JSON-RPC 2.0) unter `POST /mcp`.
//! Anmeldung mit API-Token: `Authorization: Bearer nrzgp_…`.

use std::path::PathBuf;

use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use nrz_gp_common::{CreateServer, Flavor, Game, InventoryOp, LaunchKind, PlayerAction, UpdateServer};
use serde_json::{Value, json};

use crate::{
    auth::authenticate,
    backups,
    error::{AppError, AppResult},
    files::PathQuery,
    minecraft, remote, servers,
    state::AppState,
    util::{rel_path, safe_join},
};

const PROTOCOL: &str = "2025-06-18";

pub async fn get_info() -> Response {
    (StatusCode::METHOD_NOT_ALLOWED, "nrzGamePanel MCP: POST JSON-RPC an /mcp (Bearer-Token)").into_response()
}

pub async fn handle(State(app): State<AppState>, headers: HeaderMap, Json(req): Json<Value>) -> Response {
    if authenticate(&app, &headers, None).await.is_none() {
        return (StatusCode::UNAUTHORIZED, Json(json!({"error": "API-Token fehlt oder ungültig"}))).into_response();
    }
    // Batch oder Einzelanfrage
    if let Value::Array(items) = req {
        let mut out = Vec::new();
        for item in items {
            if let Some(r) = dispatch(&app, item).await {
                out.push(r);
            }
        }
        return Json(Value::Array(out)).into_response();
    }
    match dispatch(&app, req).await {
        Some(r) => Json(r).into_response(),
        None => StatusCode::ACCEPTED.into_response(),
    }
}

async fn dispatch(app: &AppState, req: Value) -> Option<Value> {
    let id = req.get("id").cloned();
    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
    let params = req.get("params").cloned().unwrap_or(Value::Null);
    // Benachrichtigungen (ohne id) bekommen keine Antwort.
    let id = id?;
    let result: Result<Value, (i64, String)> = match method {
        "initialize" => Ok(json!({
            "protocolVersion": params.get("protocolVersion").and_then(Value::as_str).unwrap_or(PROTOCOL),
            "capabilities": { "tools": { "listChanged": false } },
            "serverInfo": { "name": "nrzGamePanel", "version": nrz_gp_common::PANEL_VERSION },
            "instructions": "Steuert Minecraft- und Factorio-Server im nrzGamePanel: Server anlegen, ändern und löschen, starten/stoppen, Konsolenbefehle, Konsole lesen, Dateien (auch Downloads von URLs mit sha256-Prüfung und Entpacken), Spieler inkl. Inventar und Endertruhe, Backups, Ereignisse, Host-Infos. Lange Vorgänge (Installation, grosse Downloads) laufen im Hintergrund: Fortschritt mit read_console, Status mit get_server."
        })),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tools() })),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("").to_string();
            let args = params.get("arguments").cloned().unwrap_or(json!({}));
            Ok(match call(app, &name, &args).await {
                Ok(v) => json!({
                    "content": [{ "type": "text", "text": if let Value::String(s) = &v { s.clone() } else { serde_json::to_string_pretty(&v).unwrap_or_default() } }],
                    "isError": false
                }),
                Err(e) => json!({ "content": [{ "type": "text", "text": e.to_string() }], "isError": true }),
            })
        }
        "resources/list" => Ok(json!({ "resources": [] })),
        "prompts/list" => Ok(json!({ "prompts": [] })),
        _ => Err((-32601, format!("Unbekannte Methode: {method}"))),
    };
    Some(match result {
        Ok(r) => json!({ "jsonrpc": "2.0", "id": id, "result": r }),
        Err((code, msg)) => json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": msg } }),
    })
}

fn tool(name: &str, description: &str, props: Value, required: &[&str]) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": { "type": "object", "properties": props, "required": required }
    })
}

fn tools() -> Vec<Value> {
    let sid = json!({ "type": "string", "description": "Server-ID (aus list_servers)" });
    let str_ = json!({ "type": "string" });
    vec![
        tool("system_info", "Host: CPU, RAM, freier Speicher, Java-Installationen, Panel-Version, öffentlicher Hostname.", json!({}), &[]),
        tool(
            "check_port",
            "Prüfen, ob ein Port frei ist (kein Panel-Server und auf dem Host unbelegt).",
            json!({ "port": { "type": "integer" }, "game": { "type": "string", "enum": ["minecraft", "factorio"], "default": "minecraft" } }),
            &["port"],
        ),
        tool("list_servers", "Alle Server mit Status, Spielern, CPU/RAM.", json!({}), &[]),
        tool(
            "create_server",
            "Neuen Server anlegen und im Hintergrund installieren (Status `installing`, Fortschritt mit read_console). Minecraft braucht accept_eula=true (https://aka.ms/MinecraftEULA). flavor: vanilla, paper, purpur, folia, fabric, forge, neo_forge; Factorio: game=factorio. port 0 = nächster freier.",
            json!({
                "name": str_,
                "game": { "type": "string", "enum": ["minecraft", "factorio"], "default": "minecraft" },
                "flavor": { "type": "string", "default": "vanilla" },
                "version": { "type": "string", "description": "Spielversion, z. B. 1.20.4; leer = neueste" },
                "loader_version": { "type": "string", "description": "Fabric/Forge/NeoForge-Loader; leer = neuester" },
                "memory_mb": { "type": "integer", "default": 4096 },
                "port": { "type": "integer", "default": 0 },
                "accept_eula": { "type": "boolean" },
                "motd": str_, "max_players": { "type": "integer" }, "online_mode": { "type": "boolean" },
                "difficulty": str_, "gamemode": str_, "seed": str_,
                "auto_start": { "type": "boolean", "default": false }
            }),
            &["name"],
        ),
        tool(
            "update_server",
            "Server-Konfiguration ändern (nur angegebene Felder). jar = Startdatei (java -jar <jar>). Port-/RAM-Änderungen wirken nach dem nächsten Neustart.",
            json!({
                "server_id": sid, "name": str_, "version": str_, "flavor": str_,
                "jar": { "type": "string", "description": "Startdatei relativ zum Server-Ordner" },
                "memory_mb": { "type": "integer" }, "port": { "type": "integer" },
                "jvm_args": str_, "extra_args": str_,
                "auto_start": { "type": "boolean" }, "auto_restart": { "type": "boolean" }
            }),
            &["server_id"],
        ),
        tool(
            "delete_server",
            "Server stoppen und aus dem Panel entfernen. confirm_name muss dem Server-Namen entsprechen. delete_files=true löscht auch den Ordner (nie bei importierten Servern).",
            json!({ "server_id": sid, "confirm_name": str_, "delete_files": { "type": "boolean", "default": false } }),
            &["server_id", "confirm_name"],
        ),
        tool("get_server", "Details eines Servers inkl. Warnungen und Konfiguration.", json!({ "server_id": sid }), &["server_id"]),
        tool(
            "power",
            "Server starten, stoppen, neu starten oder hart beenden.",
            json!({ "server_id": sid, "action": { "type": "string", "enum": ["start", "stop", "restart", "kill"] } }),
            &["server_id", "action"],
        ),
        tool(
            "send_command",
            "Konsolenbefehl ausführen (ohne führenden /). Liefert die Antwort, wenn RCON aktiv ist.",
            json!({ "server_id": sid, "command": { "type": "string" } }),
            &["server_id", "command"],
        ),
        tool(
            "read_console",
            "Letzte Konsolenzeilen lesen.",
            json!({ "server_id": sid, "lines": { "type": "integer", "default": 100 } }),
            &["server_id"],
        ),
        tool(
            "list_events",
            "Letzte Ereignisse (Beitritte, Chat, Tode, Abstürze, Backups …).",
            json!({ "server_id": sid, "limit": { "type": "integer", "default": 50 } }),
            &["server_id"],
        ),
        tool("list_files", "Dateien eines Ordners im Server-Verzeichnis.", json!({ "server_id": sid, "path": { "type": "string", "default": "" } }), &["server_id"]),
        tool("read_file", "Textdatei lesen (max. 512 KB).", json!({ "server_id": sid, "path": { "type": "string" } }), &["server_id", "path"]),
        tool(
            "write_file",
            "Textdatei schreiben (überschreibt).",
            json!({ "server_id": sid, "path": { "type": "string" }, "content": { "type": "string" } }),
            &["server_id", "path", "content"],
        ),
        tool(
            "download_file",
            "Datei von einer http(s)-URL in den Server-Ordner laden. Ohne extract: path = Zieldatei (oder Ordner mit / am Ende). Mit extract: ZIP/TAR(.gz/.xz) nach path (Ordner, leer = Server-Ordner) entpacken, vorhandene Dateien werden ersetzt; strip=true lässt den einzigen obersten Ordner weg (z. B. GitHub-Archive). sha256 wird vor dem Speichern geprüft. Standard: läuft im Hintergrund (Ergebnis mit read_console); wait=true wartet auf das Ergebnis.",
            json!({
                "server_id": sid,
                "url": str_,
                "path": { "type": "string", "default": "" },
                "sha256": { "type": "string" },
                "extract": { "type": "boolean", "default": false },
                "strip": { "type": "boolean", "default": false },
                "format": { "type": "string", "enum": ["zip", "tar.gz", "tar.xz", "tar"] },
                "wait": { "type": "boolean", "default": false }
            }),
            &["server_id", "url"],
        ),
        tool(
            "delete_file",
            "Datei oder Ordner im Server-Ordner löschen.",
            json!({ "server_id": sid, "path": str_ }),
            &["server_id", "path"],
        ),
        tool("list_players", "Minecraft: Spieler (online, bekannt, OPs, Whitelist, Banns).", json!({ "server_id": sid }), &["server_id"]),
        tool(
            "get_player",
            "Minecraft: Spieler mit Position, Leben, Inventar und Endertruhe.",
            json!({ "server_id": sid, "player": { "type": "string", "description": "Name oder UUID" } }),
            &["server_id", "player"],
        ),
        tool(
            "player_action",
            "Minecraft: Spieleraktion. action: kick, ban, pardon, op, deop, whitelist_add, whitelist_remove, gamemode (mode), teleport (x,y,z), heal, feed, kill, message (text).",
            json!({
                "server_id": sid,
                "player": { "type": "string" },
                "action": { "type": "string" },
                "reason": { "type": "string" }, "mode": { "type": "string" }, "text": { "type": "string" },
                "x": { "type": "number" }, "y": { "type": "number" }, "z": { "type": "number" }
            }),
            &["server_id", "player", "action"],
        ),
        tool(
            "give_item",
            "Minecraft: Gegenstand an einen Online-Spieler geben.",
            json!({ "server_id": sid, "player": { "type": "string" }, "item": { "type": "string", "description": "z. B. minecraft:diamond" }, "count": { "type": "integer", "default": 1 } }),
            &["server_id", "player", "item"],
        ),
        tool("player_positions", "Minecraft: Positionen aller Spieler (für Karte).", json!({ "server_id": sid }), &["server_id"]),
        tool(
            "create_backup",
            "Backup erstellen (worlds_only = nur Welten).",
            json!({ "server_id": sid, "worlds_only": { "type": "boolean", "default": false } }),
            &["server_id"],
        ),
    ]
}

fn s<'a>(args: &'a Value, key: &str) -> AppResult<&'a str> {
    args.get(key).and_then(Value::as_str).ok_or_else(|| AppError::bad(format!("Parameter `{key}` fehlt")))
}

async fn call(app: &AppState, name: &str, args: &Value) -> AppResult<Value> {
    let to = |v: &dyn erased::Ser| v.json();
    match name {
        "system_info" => Ok(to(&servers::system_info(app).await)),
        "check_port" => {
            let port = args.get("port").and_then(Value::as_u64).filter(|p| (1..=65535).contains(p)).ok_or_else(|| AppError::bad("`port` fehlt"))? as u16;
            let game = match args.get("game").and_then(Value::as_str) {
                Some("factorio") => Game::Factorio,
                _ => Game::Minecraft,
            };
            Ok(to(&servers::port_check(app, port, Some(game)).await))
        }
        "create_server" => {
            let opt = |k: &str| args.get(k).and_then(Value::as_str).map(str::trim).filter(|v| !v.is_empty()).map(str::to_string);
            let game: Game = enum_arg(args, "game")?.unwrap_or(Game::Minecraft);
            let flavor: Flavor = enum_arg(args, "flavor")?.unwrap_or(if game == Game::Factorio { Flavor::Factorio } else { Flavor::Vanilla });
            let req = CreateServer {
                name: s(args, "name")?.to_string(),
                game,
                flavor,
                version: opt("version"),
                loader_version: opt("loader_version"),
                memory_mb: args.get("memory_mb").and_then(Value::as_u64).unwrap_or(4096) as u32,
                port: args.get("port").and_then(Value::as_u64).unwrap_or(0).min(65535) as u16,
                accept_eula: args.get("accept_eula").and_then(Value::as_bool).unwrap_or(false),
                motd: opt("motd"),
                max_players: args.get("max_players").and_then(Value::as_u64).map(|n| n as u32),
                online_mode: args.get("online_mode").and_then(Value::as_bool),
                difficulty: opt("difficulty"),
                gamemode: opt("gamemode"),
                seed: opt("seed"),
                auto_start: args.get("auto_start").and_then(Value::as_bool).unwrap_or(false),
            };
            Ok(to(&servers::create_server(app, req).await?))
        }
        "update_server" => {
            let id = s(args, "server_id")?;
            let st = |k: &str| args.get(k).and_then(Value::as_str).map(str::to_string);
            let b = |k: &str| args.get(k).and_then(Value::as_bool);
            let u = UpdateServer {
                name: st("name"),
                version: st("version"),
                flavor: enum_arg(args, "flavor")?,
                launch: st("jar").filter(|j| !j.trim().is_empty()).map(|jar| LaunchKind::Jar { jar }),
                java_path: None,
                memory_mb: args.get("memory_mb").and_then(Value::as_u64).map(|n| n as u32),
                jvm_args: st("jvm_args"),
                extra_args: st("extra_args"),
                port: args.get("port").and_then(Value::as_u64).filter(|p| (1..=65535).contains(p)).map(|p| p as u16),
                auto_start: b("auto_start"),
                auto_restart: b("auto_restart"),
            };
            Ok(to(&servers::update_server(app, id, u).await?))
        }
        "delete_server" => {
            let id = s(args, "server_id")?;
            let (cfg, _) = app.server(id).await?;
            if s(args, "confirm_name")?.trim() != cfg.name {
                return Err(AppError::bad(format!("confirm_name muss genau \"{}\" sein", cfg.name)));
            }
            let files = args.get("delete_files").and_then(Value::as_bool).unwrap_or(false);
            servers::delete_server(app, id, files).await?;
            Ok(json!({ "ok": true, "deleted": cfg.name, "files_deleted": files && !cfg.imported }))
        }
        "download_file" => {
            let id = s(args, "server_id")?.to_string();
            app.server(&id).await?;
            let req = remote::DownloadRequest {
                url: s(args, "url")?.trim().to_string(),
                path: args.get("path").and_then(Value::as_str).unwrap_or("").to_string(),
                sha256: args.get("sha256").and_then(Value::as_str).map(str::to_string),
                extract: args.get("extract").and_then(Value::as_bool).unwrap_or(false),
                strip: args.get("strip").and_then(Value::as_bool).unwrap_or(false),
                format: args.get("format").and_then(Value::as_str).map(str::to_string),
            };
            if args.get("wait").and_then(Value::as_bool).unwrap_or(false) {
                return Ok(Value::String(remote::run(app, &id, req).await?));
            }
            let (app2, url) = (app.clone(), req.url.clone());
            tokio::spawn(async move {
                let _ = remote::run(&app2, &id, req).await;
            });
            Ok(json!({ "started": true, "url": url, "hint": "Fortschritt und Ergebnis (✔/✖) mit read_console" }))
        }
        "delete_file" => {
            let (cfg, _) = app.server(s(args, "server_id")?).await?;
            let base = PathBuf::from(&cfg.dir);
            let p = safe_join(&base, s(args, "path")?)?;
            if p == base {
                return Err(AppError::bad("Der Server-Ordner selbst kann nicht gelöscht werden"));
            }
            if tokio::fs::symlink_metadata(&p).await?.is_dir() {
                tokio::fs::remove_dir_all(&p).await?;
            } else {
                tokio::fs::remove_file(&p).await?;
            }
            Ok(json!({ "ok": true }))
        }
        "list_servers" => {
            let mut out = Vec::new();
            for cfg in app.store.servers().await {
                let sum = servers::summary(app, cfg).await;
                out.push(json!({
                    "id": sum.config.id, "name": sum.config.name, "game": sum.config.game, "flavor": sum.config.flavor,
                    "version": sum.config.version, "status": sum.status, "port": sum.config.port, "players": sum.players,
                    "cpu_percent": sum.stats.cpu, "memory_mb": sum.stats.memory_bytes / 1024 / 1024,
                }));
            }
            Ok(Value::Array(out))
        }
        "get_server" => {
            let (cfg, _) = app.server(s(args, "server_id")?).await?;
            Ok(to(&servers::summary(app, cfg).await))
        }
        "power" => {
            let id = s(args, "server_id")?;
            let (_, rt) = app.server(id).await?;
            match s(args, "action")? {
                "start" => rt.start(app).await?,
                "stop" => rt.stop_and_wait(app).await?,
                "restart" => rt.restart(app).await?,
                "kill" => rt.kill(),
                a => return Err(AppError::bad(format!("Unbekannte Aktion {a}"))),
            }
            Ok(json!({ "ok": true, "status": rt.status() }))
        }
        "send_command" => {
            let (_, rt) = app.server(s(args, "server_id")?).await?;
            let out = rt.command(app, s(args, "command")?).await?;
            Ok(json!({ "output": out }))
        }
        "read_console" => {
            let (_, rt) = app.server(s(args, "server_id")?).await?;
            let n = args.get("lines").and_then(Value::as_u64).unwrap_or(100).min(2000) as usize;
            let text = rt.history(n).into_iter().map(|l| crate::events::strip_ansi(&l.text)).collect::<Vec<_>>().join("\n");
            Ok(Value::String(text))
        }
        "list_events" => {
            let id = s(args, "server_id")?;
            let n = args.get("limit").and_then(Value::as_u64).unwrap_or(50) as usize;
            Ok(to(&app.events.recent(Some(id), n)))
        }
        "list_files" => {
            let (cfg, _) = app.server(s(args, "server_id")?).await?;
            let base = PathBuf::from(&cfg.dir);
            let q = PathQuery { path: args.get("path").and_then(Value::as_str).unwrap_or("").into() };
            let dir = safe_join(&base, &q.path)?;
            let mut out = Vec::new();
            for e in std::fs::read_dir(&dir)?.flatten() {
                let m = e.metadata().ok();
                out.push(json!({
                    "path": rel_path(&base, &e.path()),
                    "dir": m.as_ref().is_some_and(std::fs::Metadata::is_dir),
                    "size": m.as_ref().map_or(0, std::fs::Metadata::len),
                }));
            }
            Ok(Value::Array(out))
        }
        "read_file" => {
            let (cfg, _) = app.server(s(args, "server_id")?).await?;
            let p = safe_join(&PathBuf::from(&cfg.dir), s(args, "path")?)?;
            let meta = tokio::fs::metadata(&p).await?;
            if meta.len() > 512 * 1024 {
                return Err(AppError::bad("Datei zu gross (max. 512 KB)"));
            }
            let bytes = tokio::fs::read(&p).await?;
            Ok(Value::String(String::from_utf8(bytes).map_err(|_| AppError::bad("Binärdatei"))?))
        }
        "write_file" => {
            let (cfg, _) = app.server(s(args, "server_id")?).await?;
            let p = safe_join(&PathBuf::from(&cfg.dir), s(args, "path")?)?;
            if let Some(parent) = p.parent() {
                tokio::fs::create_dir_all(parent).await?;
            }
            tokio::fs::write(&p, s(args, "content")?).await?;
            Ok(json!({ "ok": true }))
        }
        "list_players" => Ok(to(&minecraft::players_overview(app, s(args, "server_id")?).await?)),
        "get_player" => Ok(to(&minecraft::player_detail(app, s(args, "server_id")?, s(args, "player")?).await?)),
        "player_action" => {
            let id = s(args, "server_id")?;
            ensure_minecraft(app, id).await?;
            let opt = |k: &str| args.get(k).and_then(Value::as_str).map(str::to_string);
            let num = |k: &str| args.get(k).and_then(Value::as_f64).ok_or_else(|| AppError::bad(format!("`{k}` fehlt")));
            let action = match s(args, "action")? {
                "kick" => PlayerAction::Kick { reason: opt("reason") },
                "ban" => PlayerAction::Ban { reason: opt("reason") },
                "pardon" => PlayerAction::Pardon,
                "op" => PlayerAction::Op,
                "deop" => PlayerAction::Deop,
                "whitelist_add" => PlayerAction::WhitelistAdd,
                "whitelist_remove" => PlayerAction::WhitelistRemove,
                "gamemode" => PlayerAction::Gamemode { mode: opt("mode").unwrap_or_else(|| "survival".into()) },
                "teleport" => PlayerAction::Teleport { x: num("x")?, y: num("y")?, z: num("z")?, dimension: None },
                "heal" => PlayerAction::Heal,
                "feed" => PlayerAction::Feed,
                "kill" => PlayerAction::Kill,
                "message" => PlayerAction::Message { text: opt("text").unwrap_or_default() },
                a => return Err(AppError::bad(format!("Unbekannte Aktion {a}"))),
            };
            Ok(to(&minecraft::player_action(app, id, s(args, "player")?, action).await?))
        }
        "give_item" => {
            let id = s(args, "server_id")?;
            let count = args.get("count").and_then(Value::as_u64).unwrap_or(1) as u32;
            let op = InventoryOp::Give { id: s(args, "item")?.into(), count };
            Ok(to(&minecraft::inventory_op(app, id, s(args, "player")?, op).await?))
        }
        "player_positions" => Ok(to(&minecraft::map_players(app, s(args, "server_id")?).await?)),
        "create_backup" => {
            let wo = args.get("worlds_only").and_then(Value::as_bool).unwrap_or(false);
            Ok(to(&backups::create_backup(app, s(args, "server_id")?, wo).await?))
        }
        _ => Err(AppError::bad(format!("Unbekanntes Werkzeug: {name}"))),
    }
}

/// Enum-Parameter (snake_case wie in der API) lesen, z. B. `"fabric"` → `Flavor::Fabric`.
fn enum_arg<T: serde::de::DeserializeOwned>(args: &Value, key: &str) -> AppResult<Option<T>> {
    match args.get(key).and_then(Value::as_str).map(str::trim).filter(|v| !v.is_empty()) {
        None => Ok(None),
        Some(v) => serde_json::from_value(Value::String(v.to_lowercase().replace('-', "_")))
            .map(Some)
            .map_err(|_| AppError::bad(format!("Ungültiger Wert für `{key}`: {v}"))),
    }
}

async fn ensure_minecraft(app: &AppState, id: &str) -> AppResult<()> {
    let (cfg, _) = app.server(id).await?;
    if cfg.game != Game::Minecraft {
        return Err(AppError::bad("Nur für Minecraft-Server"));
    }
    Ok(())
}

/// Kleine Hilfe, um beliebige `Serialize`-Werte als JSON zu liefern.
mod erased {
    pub trait Ser {
        fn json(&self) -> serde_json::Value;
    }
    impl<T: serde::Serialize> Ser for T {
        fn json(&self) -> serde_json::Value {
            serde_json::to_value(self).unwrap_or_default()
        }
    }
}
