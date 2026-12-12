//! Dateien von einer URL direkt in einen Server-Ordner laden (MCP `download_file`):
//! optional sha256 prüfen und ZIP/TAR entpacken, wahlweise ohne obersten Ordner.
//! Fortschritt und Ergebnis erscheinen als Panel-Zeilen in der Server-Konsole.

use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
};

use sha2::{Digest, Sha256};

use crate::{
    error::{AppError, AppResult},
    files::extract_archive,
    process::ServerRuntime,
    state::AppState,
    store::new_id,
    util::{self, safe_join},
};

#[derive(Debug, Clone)]
pub struct DownloadRequest {
    pub url: String,
    /// Ziel relativ zum Server-Ordner. Ohne Entpacken: Datei (oder Ordner mit `/` am Ende);
    /// mit Entpacken: Zielordner (leer = Server-Ordner).
    pub path: String,
    pub sha256: Option<String>,
    pub extract: bool,
    /// Beim Entpacken den einzigen obersten Ordner des Archivs weglassen (wie GitHub-Archive).
    pub strip: bool,
    /// Archivformat erzwingen (zip, tar.gz, tar.xz, tar); sonst aus der URL erkannt.
    pub format: Option<String>,
}

/// Archivendung aus Vorgabe oder URL bestimmen (auch `codeload.github.com/…/tar.gz/<ref>`).
fn archive_ext(req: &DownloadRequest) -> AppResult<&'static str> {
    let f = req.format.as_deref().unwrap_or("").trim().to_lowercase();
    let u = req.url.split(['?', '#']).next().unwrap_or("").to_lowercase();
    let pick = |s: &str| -> Option<&'static str> {
        if s == "zip" || s.ends_with(".zip") || s.contains("/zip/") || s.contains("/zipball/") {
            Some("zip")
        } else if s == "tar.gz" || s == "tgz" || s.ends_with(".tar.gz") || s.ends_with(".tgz") || s.contains("/tar.gz/") || s.contains("/tarball/") {
            Some("tar.gz")
        } else if s == "tar.xz" || s.ends_with(".tar.xz") {
            Some("tar.xz")
        } else if s == "tar" || s.ends_with(".tar") {
            Some("tar")
        } else {
            None
        }
    };
    if !f.is_empty() {
        return pick(&f).ok_or_else(|| AppError::bad(format!("Unbekanntes Format {f} (zip, tar.gz, tar.xz, tar)")));
    }
    pick(&u).ok_or_else(|| AppError::bad("Archivformat nicht erkennbar – bitte `format` angeben (zip, tar.gz, tar.xz, tar)"))
}

/// Dateiname aus der URL (letzter Pfadteil ohne Query).
fn url_file_name(url: &str) -> String {
    let path = url.split(['?', '#']).next().unwrap_or("");
    let name = path.rsplit('/').find(|s| !s.is_empty()).unwrap_or("download");
    let name = name.replace("%2B", "+").replace("%20", " ");
    if name.contains("..") || name.contains('/') { "download".into() } else { name }
}

fn sha256_file(p: &Path) -> AppResult<String> {
    let mut f = fs::File::open(p)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex::encode(h.finalize()))
}

/// Inhalt von `src` in `dst` verschieben; vorhandene Dateien werden ersetzt, Ordner zusammengeführt.
fn merge_move(src: &Path, dst: &Path) -> AppResult<()> {
    fs::create_dir_all(dst)?;
    for e in fs::read_dir(src)? {
        let e = e?;
        let from = e.path();
        let to = dst.join(e.file_name());
        let from_dir = e.file_type()?.is_dir();
        match fs::symlink_metadata(&to) {
            Ok(m) if m.is_dir() && from_dir => {
                merge_move(&from, &to)?;
                continue;
            }
            Ok(m) if m.is_dir() => fs::remove_dir_all(&to)?,
            Ok(_) => fs::remove_file(&to)?,
            Err(_) => {}
        }
        fs::rename(&from, &to)?;
    }
    Ok(())
}

/// Download (und ggf. Entpacken) ausführen. Liefert eine Zusammenfassung.
pub async fn run(app: &AppState, id: &str, req: DownloadRequest) -> AppResult<String> {
    let (cfg, rt) = app.server(id).await?;
    let base = PathBuf::from(&cfg.dir);
    let res = run_inner(app, &rt, &base, &req).await;
    match &res {
        Ok(msg) => rt.panel(format!("✔ {msg}")),
        Err(e) => rt.panel(format!("✖ Download fehlgeschlagen ({}): {e}", req.url)),
    }
    res
}

async fn run_inner(app: &AppState, rt: &ServerRuntime, base: &Path, req: &DownloadRequest) -> AppResult<String> {
    if !(req.url.starts_with("https://") || req.url.starts_with("http://")) {
        return Err(AppError::bad("Nur http(s)-URLs"));
    }
    // Ziel vor dem Download prüfen (kein Pfad ausserhalb des Server-Ordners).
    let target = safe_join(base, &req.path)?;
    let ext = if req.extract { Some(archive_ext(req)?) } else { None };
    let cache = app.config.cache_dir();
    tokio::fs::create_dir_all(&cache).await?;
    let tag = new_id(8);
    let tmp = cache.join(match ext {
        Some(e) => format!("dl-{tag}.{e}"),
        None => format!("dl-{tag}.bin"),
    });

    let label = url_file_name(&req.url);
    rt.panel(format!("⇩ Lade {label} …"));
    let mut last = 0u64;
    let dl = util::download(&app.http, &req.url, &tmp, |done, total| {
        let step = 25 * 1024 * 1024;
        if done / step > last {
            last = done / step;
            match total.filter(|t| *t > 0) {
                Some(t) => rt.panel(format!("⇩ {label}: {} von {}", util::human_bytes(done), util::human_bytes(t))),
                None => rt.panel(format!("⇩ {label}: {} geladen", util::human_bytes(done))),
            }
        }
    })
    .await;
    if let Err(e) = dl {
        let _ = tokio::fs::remove_file(&tmp).await;
        let _ = tokio::fs::remove_file(tmp.with_extension("part")).await;
        return Err(e);
    }
    let size = tokio::fs::metadata(&tmp).await.map(|m| m.len()).unwrap_or(0);

    if let Some(want) = req.sha256.as_deref().map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty()) {
        let t = tmp.clone();
        let got = tokio::task::spawn_blocking(move || sha256_file(&t)).await??;
        if got != want {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(AppError::bad(format!("sha256 stimmt nicht: erwartet {want}, erhalten {got}")));
        }
        rt.panel(format!("⇩ {label}: sha256 geprüft"));
    }

    if !req.extract {
        let mut dest = target;
        if req.path.trim().is_empty() || req.path.ends_with('/') || dest.is_dir() {
            dest = dest.join(&label);
        }
        if dest == base {
            return Err(AppError::bad("Ungültiges Ziel"));
        }
        if let Some(p) = dest.parent() {
            tokio::fs::create_dir_all(p).await?;
        }
        if tokio::fs::rename(&tmp, &dest).await.is_err() {
            tokio::fs::copy(&tmp, &dest).await?;
            let _ = tokio::fs::remove_file(&tmp).await;
        }
        let rel = crate::util::rel_path(base, &dest);
        return Ok(format!("{label} gespeichert als {rel} ({})", util::human_bytes(size)));
    }

    let dest = target;
    let work = cache.join(format!("x-{tag}"));
    rt.panel(format!("⇩ Entpacke {label} ({}) …", util::human_bytes(size)));
    let (a, w, d, strip) = (tmp.clone(), work.clone(), dest.clone(), req.strip);
    let res = tokio::task::spawn_blocking(move || -> AppResult<usize> {
        fs::create_dir_all(&w)?;
        extract_archive(&a, &w)?;
        let mut src = w.clone();
        if strip {
            let entries: Vec<_> = fs::read_dir(&w)?.flatten().collect();
            match entries.as_slice() {
                [only] if only.file_type().is_ok_and(|t| t.is_dir()) => src = only.path(),
                _ => return Err(AppError::bad("`strip`: Archiv hat keinen einzelnen obersten Ordner")),
            }
        }
        let n = fs::read_dir(&src)?.count();
        merge_move(&src, &d)?;
        Ok(n)
    })
    .await;
    let _ = tokio::fs::remove_file(&tmp).await;
    let _ = tokio::fs::remove_dir_all(&work).await;
    let n = res??;
    let rel = crate::util::rel_path(base, &dest);
    let rel = if rel.is_empty() { "/".into() } else { rel };
    Ok(format!("{label} entpackt nach {rel} ({n} Einträge, {})", util::human_bytes(size)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(url: &str, format: Option<&str>) -> DownloadRequest {
        DownloadRequest { url: url.into(), path: String::new(), sha256: None, extract: true, strip: true, format: format.map(Into::into) }
    }

    #[test]
    fn detects_archive_formats() {
        assert_eq!(archive_ext(&req("https://codeload.github.com/a/b/tar.gz/abc123", None)).unwrap(), "tar.gz");
        assert_eq!(archive_ext(&req("https://x.y/pack.zip?raw=true", None)).unwrap(), "zip");
        assert_eq!(archive_ext(&req("https://x.y/f.tar.xz", None)).unwrap(), "tar.xz");
        assert_eq!(archive_ext(&req("https://x.y/blob", Some("tgz"))).unwrap(), "tar.gz");
        assert!(archive_ext(&req("https://x.y/blob", None)).is_err());
    }

    #[test]
    fn file_names_from_urls() {
        assert_eq!(url_file_name("https://cdn.modrinth.com/data/x/fabric-api-0.97.3%2B1.20.4.jar"), "fabric-api-0.97.3+1.20.4.jar");
        assert_eq!(url_file_name("https://meta.fabricmc.net/v2/x/server/jar"), "jar");
        assert_eq!(url_file_name("https://x.y/a.zip?raw=true"), "a.zip");
    }

    #[test]
    fn merge_move_merges_and_replaces() {
        let root = std::env::temp_dir().join(format!("nrzgp-merge-{}", new_id(6)));
        let (src, dst) = (root.join("src"), root.join("dst"));
        fs::create_dir_all(src.join("world/data")).unwrap();
        fs::create_dir_all(dst.join("world")).unwrap();
        fs::write(src.join("world/data/a.dat"), "neu").unwrap();
        fs::write(src.join("server.properties"), "neu").unwrap();
        fs::write(dst.join("server.properties"), "alt").unwrap();
        fs::write(dst.join("world/keep.txt"), "bleibt").unwrap();
        merge_move(&src, &dst).unwrap();
        assert_eq!(fs::read_to_string(dst.join("server.properties")).unwrap(), "neu");
        assert_eq!(fs::read_to_string(dst.join("world/data/a.dat")).unwrap(), "neu");
        assert_eq!(fs::read_to_string(dst.join("world/keep.txt")).unwrap(), "bleibt");
        fs::remove_dir_all(root).unwrap();
    }
}
