//! Declarative multi-job pipeline orchestrator (`--pipeline <pipeline.toml|json>`).
//!
//! Enables bounded-disk country-scale workflows:
//! 1. `[tools]` declares relative or absolute paths to `tiler`, `export`, and optional `viewer`.
//! 2. `[[jobs]]` declares IGN resources (`RGEALTI`, `BDTOPO`, `BDORTHO`, ...) and lifecycle hooks:
//!    - `on_start`: before downloading begins
//!    - `on_department`: as soon as each department finishes extracting/converting
//!    - `on_department_error`: when a department fails
//!    - `on_all_downloaded`: once all departments succeed, before final export
//!    - `on_complete`: final step (e.g., `cesium-export --to-pmtiles --max-shard-size 45G`)
//!    - `on_error`: if the job fails

use crate::api::log_line;
use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;

/// External executable paths declared in `[tools]`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ToolsConfig {
    pub tiler: Option<String>,
    pub export: Option<String>,
    pub viewer: Option<String>,
}

/// Lifecycle hooks for one pipeline job (`[jobs.hooks]` or top-level keys on a job).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PipelineHooks {
    #[serde(default)]
    pub on_start: Vec<String>,
    #[serde(default)]
    pub on_department: Vec<String>,
    #[serde(default)]
    pub on_department_error: Vec<String>,
    #[serde(default)]
    pub on_all_downloaded: Vec<String>,
    #[serde(default)]
    pub on_complete: Vec<String>,
    #[serde(default)]
    pub on_error: Vec<String>,
}

/// One resource job in `[[jobs]]`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PipelineJob {
    pub name: String,
    pub resource: String,
    #[serde(default)]
    pub format: Option<String>,
    #[serde(default)]
    pub zone: Option<String>,
    #[serde(default)]
    pub channel: Option<String>,
    #[serde(default)]
    pub resolution: Option<String>,
    #[serde(default)]
    pub theme: Option<String>,
    #[serde(default)]
    pub layers: Option<String>,
    #[serde(default)]
    pub filter: Option<String>,
    #[serde(default)]
    pub format_mnt: Option<String>,
    #[serde(default)]
    pub work_dir: Option<String>,
    #[serde(default)]
    pub output_dir: Option<String>,
    #[serde(default = "default_true")]
    pub keep_raw: bool,
    #[serde(default)]
    pub continue_on_error: bool,
    /// Maximum number of departments allowed concurrently across download + post-processing/tiling.
    /// When set (e.g. `2`), downloading of department N+1 overlaps with tiling of department N
    /// while strictly bounding raw disk usage.
    #[serde(default)]
    pub max_in_flight_departments: Option<usize>,
    #[serde(default)]
    pub hooks: PipelineHooks,
}

fn default_true() -> bool {
    true
}

/// Top-level pipeline manifest (`.json` or `.toml`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PipelineConfig {
    #[serde(default)]
    pub tools: ToolsConfig,
    #[serde(default)]
    pub jobs: Vec<PipelineJob>,
}

/// Persistent resume state stored at `<work_dir>/.pipeline-state.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PipelineJobState {
    pub completed_departments: HashSet<String>,
    pub all_downloaded_done: bool,
    pub completed: bool,
}

impl PipelineJobState {
    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(p) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(p)?;
        }
        let mut tmp = path.as_os_str().to_os_string();
        tmp.push(".tmp");
        let tmp_path = PathBuf::from(tmp);
        std::fs::write(&tmp_path, serde_json::to_string_pretty(self)?)?;
        std::fs::rename(&tmp_path, path)?;
        Ok(())
    }
}

/// Resolved executable paths for `{tiler}`, `{export}`, `{viewer}`.
#[derive(Debug, Clone, Default)]
pub struct ResolvedTools {
    pub tiler: String,
    pub export: String,
    pub viewer: String,
}

/// Resolve a configured tool path (relative to `base_dir`, or CWD, or `$PATH`).
pub fn resolve_tool_path(raw: Option<&str>, base_dir: &Path, default_bin: &str) -> Result<String> {
    let candidate = match raw {
        Some(s) if !s.trim().is_empty() => s.trim(),
        _ => return Ok(default_bin.to_string()),
    };
    let p = Path::new(candidate);
    if p.is_absolute() {
        if p.exists() {
            return Ok(p.to_string_lossy().into_owned());
        }
        return Err(anyhow!("Configured tool not found: '{}'", p.display()));
    }
    if candidate.contains('/') || candidate.contains('\\') {
        let rel = base_dir.join(p);
        if rel.exists() {
            return Ok(rel
                .canonicalize()
                .unwrap_or(rel)
                .to_string_lossy()
                .into_owned());
        }
        let cwd_rel = std::env::current_dir()?.join(p);
        if cwd_rel.exists() {
            return Ok(cwd_rel
                .canonicalize()
                .unwrap_or(cwd_rel)
                .to_string_lossy()
                .into_owned());
        }
        return Err(anyhow!(
            "Configured tool '{}' not found relative to '{}' or CWD",
            candidate,
            base_dir.display()
        ));
    }
    Ok(candidate.to_string())
}

impl PipelineConfig {
    /// Load a `.json` or `.toml` pipeline declaration file.
    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("Failed to read pipeline file '{}'", path.display()))?;
        let lower = path.to_string_lossy().to_ascii_lowercase();
        if lower.ends_with(".json") {
            serde_json::from_str(&raw)
                .with_context(|| format!("Invalid JSON in pipeline '{}'", path.display()))
        } else {
            parse_pipeline_toml(&raw)
                .with_context(|| format!("Invalid TOML in pipeline '{}'", path.display()))
        }
    }

    pub fn resolve_tools(&self, base_dir: &Path) -> Result<ResolvedTools> {
        Ok(ResolvedTools {
            tiler: resolve_tool_path(self.tools.tiler.as_deref(), base_dir, "cesium-tiler")?,
            export: resolve_tool_path(self.tools.export.as_deref(), base_dir, "cesium-export")?,
            viewer: resolve_tool_path(self.tools.viewer.as_deref(), base_dir, "cesium-viewer")?,
        })
    }
}

/// Expand `{key}` placeholders in a hook command template.
pub fn expand_template(template: &str, vars: &BTreeMap<&str, String>) -> String {
    let mut out = template.to_string();
    for (k, v) in vars {
        out = out.replace(&format!("{{{k}}}"), v);
    }
    out
}

/// Execute a list of hook commands sequentially, failing on the first non-zero exit code.
pub fn run_hooks(
    hook_name: &str,
    commands: &[String],
    vars: &BTreeMap<&str, String>,
) -> Result<()> {
    for raw_cmd in commands {
        let cmd_str = expand_template(raw_cmd, vars);
        log_line(&format!("[hook:{hook_name}] $ {cmd_str}"));
        let status = if cfg!(windows) {
            Command::new("cmd").args(["/C", &cmd_str]).status()
        } else {
            Command::new("sh").args(["-c", &cmd_str]).status()
        }
        .with_context(|| format!("Failed to spawn hook '{hook_name}': {cmd_str}"))?;

        if !status.success() {
            return Err(anyhow!(
                "Hook '{hook_name}' failed with exit code {:?}: {cmd_str}",
                status.code()
            ));
        }
    }
    Ok(())
}

/// Recursively compute total file bytes inside `path` (best-effort, ignores vanished temp files).
pub fn dir_size_bytes(path: &Path) -> u64 {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.is_file() {
        return meta.len();
    }
    if !meta.is_dir() {
        return 0;
    }
    let mut total = 0u64;
    if let Ok(entries) = std::fs::read_dir(path) {
        for entry in entries.flatten() {
            total = total.saturating_add(dir_size_bytes(&entry.path()));
        }
    }
    total
}

/// Write JSON + README-ready Markdown benchmark metrics into `<work_dir>/benchmark_metrics.{json,md}`.
#[derive(Debug, Clone, Serialize)]
pub struct JobBenchmarkMetrics {
    pub job: String,
    pub resource: String,
    pub deliveries: usize,
    pub elapsed_secs: f64,
    pub cumulative_raw_bytes: u64,
    pub peak_disk_bytes: u64,
    pub final_output_bytes: u64,
    pub compression_ratio: f64,
    pub disk_saving_pct: f64,
}

pub fn write_benchmark_report(work_dir: &Path, m: &JobBenchmarkMetrics) -> Result<()> {
    let json_path = work_dir.join("benchmark_metrics.json");
    std::fs::write(&json_path, serde_json::to_string_pretty(m)?)?;

    let to_gib = |b: u64| b as f64 / (1024.0 * 1024.0 * 1024.0);
    let mins = m.elapsed_secs / 60.0;
    let md = format!(
        "### Benchmark Pipeline `{}` ({})\n\n\
         | Metric | Value |\n\
         | :--- | :--- |\n\
         | Deliveries processed | **{}** |\n\
         | Total wall time | **{:.1} s** ({:.1} min) |\n\
         | Cumulative raw input (decompressed) | **{:.2} GiB** |\n\
         | Peak disk footprint (`work_dir` + `output_dir`) | **{:.2} GiB** (**{:.1}%** peak savings vs raw) |\n\
         | Final deployable output | **{:.2} GiB** (**{:.2}×** compression vs raw) |\n",
        m.job,
        m.resource,
        m.deliveries,
        m.elapsed_secs,
        mins,
        to_gib(m.cumulative_raw_bytes),
        to_gib(m.peak_disk_bytes),
        m.disk_saving_pct,
        to_gib(m.final_output_bytes),
        m.compression_ratio,
    );
    std::fs::write(work_dir.join("benchmark_metrics.md"), md)?;
    Ok(())
}

/// Minimal dependency-free TOML parser for `[tools]` + `[[jobs]]` + `[jobs.hooks]`.
fn parse_pipeline_toml(src: &str) -> Result<PipelineConfig> {
    let mut cfg = PipelineConfig {
        tools: ToolsConfig::default(),
        jobs: Vec::new(),
    };

    #[derive(PartialEq)]
    enum Section {
        Root,
        Tools,
        Job,
        JobHooks,
    }
    let mut section = Section::Root;
    let mut lines_iter = src.lines().peekable();

    while let Some(raw_line) = lines_iter.next() {
        let line = strip_toml_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if line == "[tools]" {
            section = Section::Tools;
            continue;
        }
        if line == "[[jobs]]" {
            cfg.jobs.push(PipelineJob {
                name: String::new(),
                resource: String::new(),
                format: None,
                zone: None,
                channel: None,
                resolution: None,
                theme: None,
                layers: None,
                filter: None,
                format_mnt: None,
                work_dir: None,
                output_dir: None,
                keep_raw: true,
                continue_on_error: false,
                max_in_flight_departments: None,
                hooks: PipelineHooks::default(),
            });
            section = Section::Job;
            continue;
        }
        if line == "[jobs.hooks]" {
            if cfg.jobs.is_empty() {
                return Err(anyhow!("[jobs.hooks] must appear inside a [[jobs]] block"));
            }
            section = Section::JobHooks;
            continue;
        }

        let Some((k_raw, v_raw)) = line.split_once('=') else {
            return Err(anyhow!("Expected key = value, got: {line}"));
        };
        let key = k_raw.trim();
        let mut val = v_raw.trim().to_string();
        // Support multi-line arrays `[ ... ]`
        if val.starts_with('[') && !val.ends_with(']') {
            for next_l in lines_iter.by_ref() {
                let cleaned = strip_toml_comment(next_l).trim();
                val.push(' ');
                val.push_str(cleaned);
                if cleaned.ends_with(']') {
                    break;
                }
            }
        }

        match section {
            Section::Root => {}
            Section::Tools => {
                let s = parse_toml_string(&val)?;
                match key {
                    "tiler" => cfg.tools.tiler = Some(s),
                    "export" => cfg.tools.export = Some(s),
                    "viewer" => cfg.tools.viewer = Some(s),
                    other => return Err(anyhow!("Unknown [tools] key '{other}'")),
                }
            }
            Section::Job => {
                let job = cfg.jobs.last_mut().unwrap();
                match key {
                    "name" => job.name = parse_toml_string(&val)?,
                    "resource" => job.resource = parse_toml_string(&val)?,
                    "format" => job.format = Some(parse_toml_string(&val)?),
                    "zone" => job.zone = Some(parse_toml_string(&val)?),
                    "channel" => job.channel = Some(parse_toml_string(&val)?),
                    "resolution" => job.resolution = Some(parse_toml_string(&val)?),
                    "theme" => job.theme = Some(parse_toml_string(&val)?),
                    "layers" => job.layers = Some(parse_toml_string(&val)?),
                    "filter" => job.filter = Some(parse_toml_string(&val)?),
                    "format_mnt" => job.format_mnt = Some(parse_toml_string(&val)?),
                    "work_dir" => job.work_dir = Some(parse_toml_string(&val)?),
                    "output_dir" => job.output_dir = Some(parse_toml_string(&val)?),
                    "keep_raw" => job.keep_raw = parse_toml_bool(&val)?,
                    "continue_on_error" => job.continue_on_error = parse_toml_bool(&val)?,
                    "max_in_flight_departments" => {
                        let n = val
                            .trim()
                            .parse::<usize>()
                            .map_err(|_| anyhow!("Expected positive integer for max_in_flight_departments, got: {val}"))?;
                        job.max_in_flight_departments = Some(n.max(1));
                    }
                    "on_start" => job.hooks.on_start = parse_toml_string_array(&val)?,
                    "on_department" => job.hooks.on_department = parse_toml_string_array(&val)?,
                    "on_department_error" => {
                        job.hooks.on_department_error = parse_toml_string_array(&val)?
                    }
                    "on_all_downloaded" => {
                        job.hooks.on_all_downloaded = parse_toml_string_array(&val)?
                    }
                    "on_complete" => job.hooks.on_complete = parse_toml_string_array(&val)?,
                    "on_error" => job.hooks.on_error = parse_toml_string_array(&val)?,
                    other => return Err(anyhow!("Unknown [[jobs]] key '{other}'")),
                }
            }
            Section::JobHooks => {
                let job = cfg.jobs.last_mut().unwrap();
                match key {
                    "on_start" => job.hooks.on_start = parse_toml_string_array(&val)?,
                    "on_department" => job.hooks.on_department = parse_toml_string_array(&val)?,
                    "on_department_error" => {
                        job.hooks.on_department_error = parse_toml_string_array(&val)?
                    }
                    "on_all_downloaded" => {
                        job.hooks.on_all_downloaded = parse_toml_string_array(&val)?
                    }
                    "on_complete" => job.hooks.on_complete = parse_toml_string_array(&val)?,
                    "on_error" => job.hooks.on_error = parse_toml_string_array(&val)?,
                    other => return Err(anyhow!("Unknown [jobs.hooks] key '{other}'")),
                }
            }
        }
    }

    for job in &cfg.jobs {
        if job.name.is_empty() || job.resource.is_empty() {
            return Err(anyhow!(
                "Every [[jobs]] entry must specify non-empty 'name' and 'resource'"
            ));
        }
    }
    Ok(cfg)
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_dq = false;
    let mut in_sq = false;
    let mut escaped = false;
    for (i, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && in_dq {
            escaped = true;
            continue;
        }
        if ch == '"' && !in_sq {
            in_dq = !in_dq;
        } else if ch == '\'' && !in_dq {
            in_sq = !in_sq;
        } else if ch == '#' && !in_dq && !in_sq {
            return &line[..i];
        }
    }
    line
}

fn parse_toml_string(v: &str) -> Result<String> {
    let t = v.trim();
    if t.starts_with('"') && t.ends_with('"') && t.len() >= 2 {
        Ok(serde_json::from_str::<String>(t)?)
    } else if t.starts_with('\'') && t.ends_with('\'') && t.len() >= 2 {
        Ok(t[1..t.len() - 1].to_string())
    } else {
        Err(anyhow!("Expected quoted string, got: {t}"))
    }
}

fn parse_toml_bool(v: &str) -> Result<bool> {
    match v.trim() {
        "true" => Ok(true),
        "false" => Ok(false),
        other => Err(anyhow!("Expected boolean (true/false), got: {other}")),
    }
}

fn parse_toml_string_array(v: &str) -> Result<Vec<String>> {
    let t = v.trim();
    if !t.starts_with('[') || !t.ends_with(']') {
        return Err(anyhow!("Expected string array [...], got: {t}"));
    }
    let inner = t[1..t.len() - 1].trim();
    if inner.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_dq = false;
    let mut in_sq = false;
    let mut escaped = false;
    for ch in inner.chars() {
        if escaped {
            cur.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' && in_dq {
            cur.push(ch);
            escaped = true;
            continue;
        }
        if ch == '"' && !in_sq {
            in_dq = !in_dq;
            cur.push(ch);
        } else if ch == '\'' && !in_dq {
            in_sq = !in_sq;
            cur.push(ch);
        } else if ch == ',' && !in_dq && !in_sq {
            let item = cur.trim();
            if !item.is_empty() {
                out.push(parse_toml_string(item)?);
            }
            cur.clear();
        } else {
            cur.push(ch);
        }
    }
    let item = cur.trim();
    if !item.is_empty() {
        out.push(parse_toml_string(item)?);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_pipeline_toml_with_hooks_and_tools() {
        let toml = r#"
[tools]
tiler  = "./target/release/cesium-tiler"
export = "/usr/local/bin/cesium-export"

[[jobs]]
name = "rgealti"
resource = "RGEALTI"
format = "TIF"
zone = "FXX"
work_dir = "./work/rgealti"
keep_raw = false
max_in_flight_departments = 2
on_start = ["echo start {job}"]
on_department = [
  "{tiler} build -i {dept_raw_dir} -o {parts_dir}/{dept}.sqlite --min-zoom 17 --max-zoom 17"
]
on_all_downloaded = [
  "{tiler} merge -i {parts_dir} -o {work_dir}/{job}.sqlite --delete-inputs"
]
on_complete = [
  "{export} -i {work_dir}/{job}.sqlite -o ./out --to-pmtiles ./out/rgealti.pmtiles --max-shard-size 45G --no-db-copy"
]
"#;
        let cfg = parse_pipeline_toml(toml).unwrap();
        assert_eq!(
            cfg.tools.tiler.as_deref(),
            Some("./target/release/cesium-tiler")
        );
        assert_eq!(cfg.jobs.len(), 1);
        assert!(!cfg.jobs[0].keep_raw);
        assert_eq!(cfg.jobs[0].max_in_flight_departments, Some(2));
        assert_eq!(cfg.jobs[0].hooks.on_department.len(), 1);
        assert_eq!(cfg.jobs[0].hooks.on_all_downloaded.len(), 1);
        assert_eq!(cfg.jobs[0].hooks.on_complete.len(), 1);
    }

    #[test]
    fn expand_template_replaces_all_placeholders() {
        let mut vars = BTreeMap::new();
        vars.insert("tiler", "/bin/cesium-tiler".to_string());
        vars.insert("dept", "D075".to_string());
        vars.insert("dept_raw_dir", "/tmp/raw/D075".to_string());
        let cmd = expand_template("{tiler} build -i {dept_raw_dir} # {dept}", &vars);
        assert_eq!(cmd, "/bin/cesium-tiler build -i /tmp/raw/D075 # D075");
    }

    #[test]
    fn loads_example_bdalti_25m_pipeline_toml() {
        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let example = manifest_dir.join("../../recipes/pipeline_bdalti_25m.toml");
        let cfg = PipelineConfig::load(&example).unwrap();
        assert_eq!(cfg.jobs.len(), 1);
        assert_eq!(cfg.jobs[0].resource, "BDALTI");
        assert_eq!(cfg.jobs[0].format.as_deref(), Some("ASC"));
        assert_eq!(cfg.jobs[0].resolution.as_deref(), Some("25m"));
        assert_eq!(cfg.jobs[0].zone.as_deref(), Some("all"));
        assert!(!cfg.jobs[0].keep_raw);
    }

    #[test]
    fn loads_example_rgealti_1m_pipeline_toml() {
        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let example = manifest_dir.join("../../recipes/pipeline_rgealti_1m.toml");
        let cfg = PipelineConfig::load(&example).unwrap();
        assert_eq!(cfg.jobs.len(), 1);
        assert_eq!(cfg.jobs[0].resource, "RGEALTI");
        assert_eq!(cfg.jobs[0].format.as_deref(), Some("TIFF"));
        assert_eq!(cfg.jobs[0].resolution.as_deref(), Some("1m"));
        assert_eq!(cfg.jobs[0].zone.as_deref(), Some("all"));
        assert!(!cfg.jobs[0].keep_raw);
    }
}
