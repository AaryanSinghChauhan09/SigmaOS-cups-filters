#![forbid(unsafe_code)]
// SPDX-License-Identifier: GPL-3.0-or-later
//! SigmaOS-cups-filters: real CUPS filter-chain engine data + runner.
//!
//! Parses `/usr/share/cups/mime/*.convs` (conversion rules:
//! `srctype dsttype cost filter...`), `*.types` (MIME detection rules),
//! inventories `/usr/lib/cups/filter/` binaries, resolves conversion
//! paths, and runs `cupsfilter`/`lpinfo`.
//!
//! Env overrides: `SIGMAOS_CUPS_MIME_DIR`, `SIGMAOS_CUPS_FILTER_DIR`,
//! `SIGMAOS_CUPSFILTER`, `SIGMAOS_LPINFO`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

/// Directory holding cups mime rule files.
pub fn mime_dir() -> PathBuf {
    std::env::var("SIGMAOS_CUPS_MIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/usr/share/cups/mime"))
}

/// Directory holding cups filter binaries.
pub fn filter_dir() -> PathBuf {
    std::env::var("SIGMAOS_CUPS_FILTER_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/usr/lib/cups/filter"))
}

fn bin(env: &str, default: &str) -> PathBuf {
    std::env::var(env)
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(default))
}

// ---------- .convs parsing ----------

/// One conversion rule from a `.convs` file.
#[derive(Debug, Clone, PartialEq)]
pub struct ConvRule {
    /// Source MIME type.
    pub src: String,
    /// Destination MIME type.
    pub dst: String,
    /// Cost (lower is preferred).
    pub cost: u32,
    /// Filter program names applied in order (`-` = none/type change only).
    pub filters: Vec<String>,
    /// Source file the rule came from.
    pub origin: String,
}

/// Join `\`-continued lines, strip comments, yield logical lines.
fn logical_lines(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for raw in text.lines() {
        // strip comments (# to EOL) — but keep content before '#'
        let line = match raw.find('#') {
            Some(i) => &raw[..i],
            None => raw,
        };
        let line = line.trim_end();
        if line.ends_with('\\') {
            cur.push_str(line.trim_end_matches('\\'));
            cur.push(' ');
        } else {
            cur.push_str(line);
            let t = cur.trim();
            if !t.is_empty() {
                out.push(t.to_string());
            }
            cur.clear();
        }
    }
    if !cur.trim().is_empty() {
        out.push(cur.trim().to_string());
    }
    out
}

/// Parse `.convs` content into rules.
pub fn parse_convs(text: &str, origin: &str) -> Vec<ConvRule> {
    let mut rules = Vec::new();
    for line in logical_lines(text) {
        let toks: Vec<&str> = line.split_whitespace().collect();
        if toks.len() < 3 {
            continue;
        }
        let (Ok(cost), src, dst) = (toks[2].parse::<u32>(), toks[0], toks[1]) else {
            continue;
        };
        let filters: Vec<String> = toks[3..]
            .iter()
            .filter(|f| **f != "-")
            .map(|s| s.to_string())
            .collect();
        rules.push(ConvRule {
            src: src.to_string(),
            dst: dst.to_string(),
            cost,
            filters,
            origin: origin.to_string(),
        });
    }
    rules
}

/// Load all `*.convs` files under `dir`.
pub fn load_convs(dir: &Path) -> io::Result<Vec<ConvRule>> {
    let mut rules = Vec::new();
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(rules),
        Err(e) => return Err(e),
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "convs"))
        .collect();
    files.sort();
    for f in files {
        let text = fs::read_to_string(&f)?;
        rules.extend(parse_convs(&text, &f.display().to_string()));
    }
    Ok(rules)
}

/// Find the lowest-cost direct rule src→dst.
pub fn find_rule<'a>(rules: &'a [ConvRule], src: &str, dst: &str) -> Option<&'a ConvRule> {
    rules
        .iter()
        .filter(|r| r.src == src && r.dst == dst)
        .min_by_key(|r| r.cost)
}

/// BFS shortest conversion path src→dst over rules (max depth 4 hops).
/// Returns Vec of (rule, applied_filters) steps.
pub fn find_path(rules: &[ConvRule], src: &str, dst: &str) -> Option<Vec<ConvRule>> {
    if src == dst {
        return Some(Vec::new());
    }
    // adjacency: src -> rules sorted by cost
    let mut adj: BTreeMap<&str, Vec<&ConvRule>> = BTreeMap::new();
    for r in rules {
        adj.entry(r.src.as_str()).or_default().push(r);
    }
    for v in adj.values_mut() {
        v.sort_by_key(|r| r.cost);
    }
    // BFS over mime types; state = (current type, rules so far)
    let mut queue: VecDeque<(String, Vec<ConvRule>)> = VecDeque::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    queue.push_back((src.to_string(), Vec::new()));
    seen.insert(src.to_string());
    let mut depth_guard = 0usize;
    while let Some((cur, path)) = queue.pop_front() {
        depth_guard += 1;
        if depth_guard > 512 {
            break;
        }
        if path.len() >= 4 {
            continue;
        }
        if let Some(rs) = adj.get(cur.as_str()) {
            for r in rs {
                if seen.contains(&r.dst) && r.dst != dst {
                    continue;
                }
                let mut p = path.clone();
                p.push((*r).clone());
                if r.dst == dst {
                    return Some(p);
                }
                seen.insert(r.dst.clone());
                queue.push_back((r.dst.clone(), p));
            }
        }
    }
    None
}

// ---------- .types parsing ----------

/// A MIME type entry from a `.types` file.
#[derive(Debug, Clone, PartialEq)]
pub struct MimeEntry {
    /// `type/subtype`.
    pub mime: String,
    /// Detection rule expressions (regex/string/contains/...)
    /// joined across continuation lines.
    pub rules: Vec<String>,
    /// Source file.
    pub origin: String,
}

/// Parse `.types` content. Format: `mime/type<ws>rule [rule...]` where a
/// rule may span `\`-continued lines.
pub fn parse_types(text: &str, origin: &str) -> Vec<MimeEntry> {
    let mut out = Vec::new();
    for line in logical_lines(text) {
        // mime type is first token containing '/'
        let mut it = line.splitn(2, char::is_whitespace);
        let (Some(mime), Some(rest)) = (it.next(), it.next()) else {
            continue;
        };
        if !mime.contains('/') {
            continue;
        }
        let rules: Vec<String> = rest.split_whitespace().map(|s| s.to_string()).collect();
        out.push(MimeEntry {
            mime: mime.to_string(),
            rules,
            origin: origin.to_string(),
        });
    }
    out
}

/// Load all `*.types` files.
pub fn load_types(dir: &Path) -> io::Result<Vec<MimeEntry>> {
    let mut out = Vec::new();
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(e),
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "types"))
        .collect();
    files.sort();
    for f in files {
        let text = fs::read_to_string(&f)?;
        out.extend(parse_types(&text, &f.display().to_string()));
    }
    Ok(out)
}

// ---------- filter inventory ----------

/// List executable filter binaries in the cups filter dir.
pub fn filter_inventory(dir: &Path) -> io::Result<Vec<String>> {
    let mut names = Vec::new();
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(names),
        Err(e) => return Err(e),
    };
    for e in entries.flatten() {
        let p = e.path();
        if p.is_file() {
            // any regular file counts as a potential filter
            if let Some(n) = p.file_name().and_then(|s| s.to_str()) {
                names.push(n.to_string());
            }
        }
    }
    names.sort();
    Ok(names)
}

// ---------- lpinfo -m ----------

/// A PPD/model entry from `lpinfo -m`.
#[derive(Debug, Clone, PartialEq)]
pub struct Model {
    /// PPD URI (e.g. `foomatic-db-compressed-ppds:0/ppd/.../x.ppd`).
    pub ppd_uri: String,
    /// Display model name.
    pub name: String,
    /// Driver/format tag (e.g. `Foomatic/md2k`).
    pub driver: String,
}

/// Parse `lpinfo -m` output:
/// `foomatic-db-compressed-ppds:0/ppd/foomatic-ppd/Alps-MD-1000-md2k.ppd Alps MD-1000 Foomatic/md2k`
pub fn parse_lpinfo_m(text: &str) -> Vec<Model> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        // First token is the ppd uri (contains ':' and ends .ppd)
        let mut it = line.splitn(2, char::is_whitespace);
        let (Some(uri), Some(rest)) = (it.next(), it.next()) else {
            continue;
        };
        if !uri.ends_with(".ppd") && !uri.contains(":") {
            continue;
        }
        let rest = rest.trim();
        // driver is last whitespace token; name is everything between
        let (name, driver) = match rest.rsplit_once(char::is_whitespace) {
            Some((n, d)) => (n.trim().to_string(), d.to_string()),
            None => (rest.to_string(), String::new()),
        };
        out.push(Model {
            ppd_uri: uri.to_string(),
            name,
            driver,
        });
    }
    out
}

/// `lpinfo -m` model list.
pub fn models() -> io::Result<Vec<Model>> {
    let out = Command::new(bin("SIGMAOS_LPINFO", "lpinfo"))
        .arg("-m")
        .stdin(Stdio::null())
        .output()?;
    if !out.status.success() {
        return Err(io::Error::other("lpinfo -m failed"));
    }
    Ok(parse_lpinfo_m(&String::from_utf8_lossy(&out.stdout)))
}

// ---------- cupsfilter ----------

/// Arguments for a cupsfilter conversion.
#[derive(Debug, Clone, Default)]
pub struct FilterOpts {
    /// Input MIME type (`-i`).
    pub input_mime: Option<String>,
    /// Output MIME type (`-m`).
    pub output_mime: Option<String>,
    /// Target printer (`-d`).
    pub printer: Option<String>,
    /// Copies (`-n`).
    pub copies: Option<u32>,
}

/// Build cupsfilter argv for `file`.
pub fn cupsfilter_args(file: &Path, opts: &FilterOpts) -> Vec<String> {
    let mut args = vec!["cupsfilter".to_string()];
    if let Some(m) = &opts.input_mime {
        args.push("-i".into());
        args.push(m.clone());
    }
    if let Some(m) = &opts.output_mime {
        args.push("-m".into());
        args.push(m.clone());
    }
    if let Some(p) = &opts.printer {
        args.push("-d".into());
        args.push(p.clone());
    }
    if let Some(n) = opts.copies {
        args.push("-n".into());
        args.push(n.to_string());
    }
    args.push(file.display().to_string());
    args
}

/// Run cupsfilter with a bounded wait; returns (stdout bytes, stderr).
pub fn cupsfilter_run(
    file: &Path,
    opts: &FilterOpts,
    timeout: Duration,
) -> io::Result<(Vec<u8>, String)> {
    let argv = cupsfilter_args(file, opts);
    let mut cmd = Command::new(bin("SIGMAOS_CUPSFILTER", "cupsfilter"));
    cmd.args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn()?;
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if child.try_wait()?.is_some() {
            break;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "cupsfilter timed out",
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let out = child.wait_with_output()?;
    if !out.status.success() {
        return Err(io::Error::other(format!(
            "cupsfilter failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok((
        out.stdout,
        String::from_utf8_lossy(&out.stderr).into_owned(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_convs_real_shape() {
        let text = "# comment\n\
                    text/plain\tapplication/vnd.cups-brf\t0\ttexttobrf\n\
                    application/xhtml\tapplication/vnd.cups-brf\t10\ttexttobrf\n\
                    application/pdf\tapplication/vnd.cups-postscript\t0\tpdftops\n";
        let rules = parse_convs(text, "test.convs");
        assert_eq!(rules.len(), 3);
        assert_eq!(rules[0].src, "text/plain");
        assert_eq!(rules[0].dst, "application/vnd.cups-brf");
        assert_eq!(rules[0].cost, 0);
        assert_eq!(rules[0].filters, vec!["texttobrf"]);
    }

    #[test]
    fn convs_continuation_and_dash() {
        let text = "text/html\ttext/plain\t0\t-\n\
                    image/jpeg\tapplication/vnd.cups-raster\t0\timagetoraster \\\n                    	urastertopwg\n";
        let rules = parse_convs(text, "t.convs");
        assert_eq!(rules.len(), 2);
        assert!(rules[0].filters.is_empty()); // '-' filtered out
        assert_eq!(rules[1].filters, vec!["imagetoraster", "urastertopwg"]);
    }

    #[test]
    fn find_path_direct_and_hop() {
        let rules = vec![
            ConvRule {
                src: "text/plain".into(),
                dst: "text/html".into(),
                cost: 0,
                filters: vec![],
                origin: "t".into(),
            },
            ConvRule {
                src: "text/html".into(),
                dst: "application/pdf".into(),
                cost: 0,
                filters: vec!["f".into()],
                origin: "t".into(),
            },
        ];
        let p = find_path(&rules, "text/plain", "application/pdf").unwrap();
        assert_eq!(p.len(), 2);
        assert_eq!(p[0].src, "text/plain");
        assert_eq!(p[1].dst, "application/pdf");
        // no path
        assert!(find_path(&rules, "application/pdf", "text/plain").is_none());
    }

    #[test]
    fn parse_types_real_shape() {
        let text = "application/pdf\t\t\tpdf regex(0,^[\\n\\r]*%PDF)\n\
                    text/plain\t\t\tstring(0,Joliet)\n";
        let types = parse_types(text, "mime.types");
        assert_eq!(types.len(), 2);
        assert_eq!(types[0].mime, "application/pdf");
        assert!(types[0].rules.iter().any(|r| r.contains("regex")));
    }

    #[test]
    fn parse_lpinfo_m_models() {
        let text = "foomatic-db-compressed-ppds:0/ppd/foomatic-ppd/Alps-MD-1000-md2k.ppd\tAlps MD-1000\tFoomatic/md2k\n";
        let ms = parse_lpinfo_m(text);
        assert_eq!(ms.len(), 1);
        assert_eq!(ms[0].name, "Alps MD-1000");
        assert_eq!(ms[0].driver, "Foomatic/md2k");
        assert!(ms[0].ppd_uri.ends_with(".ppd"));
    }

    #[test]
    fn filter_args_built() {
        let opts = FilterOpts {
            input_mime: Some("text/plain".into()),
            output_mime: Some("application/pdf".into()),
            printer: Some("lp".into()),
            copies: Some(2),
        };
        let a = cupsfilter_args(Path::new("/tmp/x.txt"), &opts);
        assert_eq!(a[0], "cupsfilter");
        assert!(a.windows(2).any(|w| w == ["-i", "text/plain"]));
        assert!(a.windows(2).any(|w| w == ["-m", "application/pdf"]));
        assert!(a.windows(2).any(|w| w == ["-d", "lp"]));
        assert!(a.windows(2).any(|w| w == ["-n", "2"]));
        assert_eq!(a.last().unwrap(), "/tmp/x.txt");
    }
}
