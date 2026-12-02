//! Interactive terminal navigation menus (category browser, keyword search, format/zone/facet
//! selectors, and layer-by-layer vector picker with exact `gpf_dl:length` byte sizes).

use crate::api::{
    category_label, estimate_entries_volume, estimate_format_volume, estimate_resource_summary,
    extract_facets_from_title, extract_zone_from_title, format_bytes, format_cached_vol,
    format_volume_estimate, log_line, normalize_resolution, resolution_sort_key, save_volume_cache,
    FormatInfo, Resource, ResourceMeta, SubResourceEntry, VolumeCache, CATEGORY_ORDER,
    DROM_PREFIXES, LAYER_BY_LAYER_FORMATS, VECTOR_LAYER_PRESETS,
};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{self, Write};
use std::path::Path;

pub fn prompt_line(prompt: &str) -> Option<String> {
    print!("{prompt}");
    let _ = io::stdout().flush();
    let mut line = String::new();
    match io::stdin().read_line(&mut line) {
        Ok(0) | Err(_) => None,
        Ok(_) => Some(line.trim().to_string()),
    }
}

/// Interactive numbered menu with substring matching and optional `[b=back]` escape.
pub fn choose(items: &[String], prompt: &str, allow_back: bool) -> Option<usize> {
    println!();
    for (idx, item) in items.iter().enumerate() {
        println!("  {:3}. {item}", idx + 1);
    }
    let suffix = if allow_back { " [b=back]" } else { "" };
    loop {
        let choice = prompt_line(&format!("\n{prompt}{suffix}: "))?;
        let low = choice.to_ascii_lowercase();
        if allow_back && matches!(low.as_str(), "b" | "r" | "back" | "retour" | "q") {
            return None;
        }
        if let Ok(num) = choice.parse::<usize>() {
            if num >= 1 && num <= items.len() {
                return Some(num - 1);
            }
        }
        if let Some(pos) = items.iter().position(|it| it == &choice) {
            return Some(pos);
        }
        let matches: Vec<usize> = items
            .iter()
            .enumerate()
            .filter(|(_, it)| it.to_ascii_lowercase().contains(&low))
            .map(|(i, _)| i)
            .collect();
        if matches.len() == 1 {
            return Some(matches[0]);
        }
        if !matches.is_empty() {
            println!("Matches:");
            for (mi, &orig) in matches.iter().enumerate() {
                println!("  {:3}. {}", mi + 1, items[orig]);
            }
            let sel = prompt_line("Pick number [b=cancel]: ")?;
            if let Ok(num) = sel.parse::<usize>() {
                if num >= 1 && num <= matches.len() {
                    return Some(matches[num - 1]);
                }
            }
        }
        println!("Unknown or ambiguous selection. Enter a number or keyword.");
    }
}

/// Category / full-catalog / keyword search browser with persistent 7-day volume estimates.
pub fn select_resource_interactive(
    resources: &[Resource],
    vol_cache: &mut VolumeCache,
    vol_cache_path: &Path,
) -> Option<Resource> {
    let mut by_cat: BTreeMap<&str, Vec<&Resource>> = BTreeMap::new();
    for r in resources {
        by_cat.entry(r.category.as_str()).or_default().push(r);
    }
    let cat_order: Vec<&str> = CATEGORY_ORDER
        .iter()
        .copied()
        .filter(|c| by_cat.contains_key(c))
        .collect();

    loop {
        let mut menu_items: Vec<String> = cat_order
            .iter()
            .map(|c| format!("{}  [{} resource(s)]", category_label(c), by_cat[c].len()))
            .collect();
        let all_idx = menu_items.len();
        menu_items.push(format!("Full catalog ({} resources)", resources.len()));
        let search_idx = menu_items.len();
        menu_items.push("Keyword search (e.g. ortho, topo, alti, scan, iris...)".to_string());

        let picked = choose(&menu_items, "IGN data category", true)?;
        let pool: Vec<&Resource> = if picked == search_idx {
            let kw = prompt_line("Keyword (e.g. ortho, topo, alti, iris, ocsge, scan): ")?;
            let kw_low = kw.to_ascii_lowercase();
            if kw_low.is_empty() {
                continue;
            }
            let matched: Vec<&Resource> = resources
                .iter()
                .filter(|r| {
                    r.name.to_ascii_lowercase().contains(&kw_low)
                        || r.title.to_ascii_lowercase().contains(&kw_low)
                        || r.summary.to_ascii_lowercase().contains(&kw_low)
                })
                .collect();
            if matched.is_empty() {
                println!("No resource matched '{kw}'.");
                continue;
            }
            matched
        } else if picked == all_idx {
            resources.iter().collect()
        } else {
            by_cat[cat_order[picked]].clone()
        };

        loop {
            let mut missing: Vec<&Resource> = pool
                .iter()
                .copied()
                .filter(|r| !vol_cache.contains_key(&r.name))
                .collect();
            if !missing.is_empty() && missing.len() <= 10 {
                log_line(&format!(
                    "Estimating volumes for {} resource(s)...",
                    missing.len()
                ));
                for (i, r) in missing.iter().enumerate() {
                    estimate_resource_summary(r, vol_cache, false);
                    if (i + 1) % 5 == 0 || i + 1 == missing.len() {
                        save_volume_cache(vol_cache_path, vol_cache);
                    }
                }
                missing.clear();
            }

            let mut lines: Vec<String> = pool
                .iter()
                .map(|r| {
                    let fmts = if r.formats.is_empty() {
                        "n/a".to_string()
                    } else {
                        r.formats.join(", ")
                    };
                    format!(
                        "{:<32} | {:>10} | {}  [{} · {} zone(s)]",
                        r.name,
                        format_cached_vol(&r.name, vol_cache),
                        r.title,
                        fmts,
                        r.zones_count
                    )
                })
                .collect();
            let est_idx = if !missing.is_empty() {
                let idx = lines.len();
                lines.push(format!(
                    "[ESTIMATE] Compute volume estimates for the {} uncached resource(s) above (7d cache)",
                    missing.len()
                ));
                Some(idx)
            } else {
                None
            };

            let Some(res_pick) = choose(&lines, "IGN resource to explore", true) else {
                break;
            };
            if est_idx == Some(res_pick) {
                log_line(&format!(
                    "Computing volume estimates for {} resource(s) (7-day persistent cache)...",
                    missing.len()
                ));
                for (i, r) in missing.iter().enumerate() {
                    estimate_resource_summary(r, vol_cache, false);
                    println!(
                        "  [{:2}/{}] {:<34} -> {}",
                        i + 1,
                        missing.len(),
                        r.name,
                        format_cached_vol(&r.name, vol_cache)
                    );
                    if (i + 1) % 5 == 0 || i + 1 == missing.len() {
                        save_volume_cache(vol_cache_path, vol_cache);
                    }
                }
                continue;
            }
            return Some(pool[res_pick].clone());
        }
    }
}

/// Format picker result (`Back` lets the caller return to resource selection).
pub enum FormatPick {
    One(FormatInfo),
    All,
    Back,
}

pub fn choose_format_interactive(
    meta: &ResourceMeta,
    category: &str,
    cli_format: Option<&str>,
    do_estimate: bool,
) -> FormatPick {
    if meta.formats.is_empty() {
        return FormatPick::All;
    }
    if let Some(cf) = cli_format {
        let low = cf.to_ascii_lowercase();
        if low == "all" {
            return FormatPick::All;
        }
        if let Some(f) = meta.formats.iter().find(|f| {
            f.term.eq_ignore_ascii_case(cf) || f.label.to_ascii_lowercase().contains(&low)
        }) {
            return FormatPick::One(f.clone());
        }
        let alias = match low.as_str() {
            "parquet" => Some("geoparquet"),
            "fgb" => Some("flatgeobuf"),
            "tif" => Some("tiff"),
            "jp2" => Some("jp2-e080"),
            _ => None,
        };
        if let Some(al) = alias {
            if let Some(f) = meta
                .formats
                .iter()
                .find(|f| f.term.eq_ignore_ascii_case(al))
            {
                return FormatPick::One(f.clone());
            }
        }
    }

    if meta.formats.len() == 1 {
        let f = &meta.formats[0];
        log_line(&format!(
            "Only one format available: {} ({})",
            f.term, f.label
        ));
        return FormatPick::One(f.clone());
    }

    let mut ordered = meta.formats.clone();
    ordered.sort_by(|a, b| {
        let rank = |f: &FormatInfo| -> u8 {
            let low = f.term.to_ascii_lowercase();
            if LAYER_BY_LAYER_FORMATS.contains(&low.as_str()) {
                0
            } else if matches!(
                f.term.to_ascii_uppercase().as_str(),
                "GPKG" | "JP2-E080" | "TIFF" | "TIF"
            ) {
                1
            } else {
                2
            }
        };
        rank(a).cmp(&rank(b)).then_with(|| a.term.cmp(&b.term))
    });

    let mut fmt_vols: HashMap<String, String> = HashMap::new();
    if do_estimate && ordered.len() <= 6 {
        log_line(&format!(
            "Estimating per-format volumes for {}...",
            meta.name
        ));
        for f in &ordered {
            fmt_vols.insert(
                f.term.clone(),
                estimate_format_volume(&meta.name, &f.term, meta.zones.len(), category),
            );
        }
    }

    let mut opts: Vec<String> = ordered
        .iter()
        .map(|f| {
            let vol_txt = fmt_vols
                .get(&f.term)
                .map(|v| format!(" [{v}]"))
                .unwrap_or_default();
            let hint = if LAYER_BY_LAYER_FORMATS.contains(&f.term.to_ascii_lowercase().as_str()) {
                "  * layer-by-layer selection"
            } else {
                ""
            };
            format!("{:<14} - {}{}{}", f.term, f.label, vol_txt, hint)
        })
        .collect();
    let all_idx = opts.len();
    opts.push("ALL            - All formats".to_string());

    match choose(&opts, &format!("Official format for {}", meta.name), true) {
        None => FormatPick::Back,
        Some(idx) if idx == all_idx => FormatPick::All,
        Some(idx) => FormatPick::One(ordered[idx].clone()),
    }
}

/// Resolve zone/territory specifications (`FRA`, `FXX`, `DROM`, `METRO`, `D005,D075`, `05,75`, `2A`, name).
/// Returns `None` on back/cancel, `Some(vec![])` for all zones, or `Some(codes)`.
pub fn choose_zones_interactive(
    meta: &ResourceMeta,
    cli_zone: Option<&str>,
) -> Option<Vec<String>> {
    if meta.zones.len() <= 1 {
        return Some(meta.zones.iter().map(|z| z.term.clone()).collect());
    }

    let zone_map: HashMap<String, &crate::api::ZoneInfo> = meta
        .zones
        .iter()
        .map(|z| (z.term.to_ascii_uppercase(), z))
        .collect();

    let resolve_spec = |spec: &str| -> Vec<String> {
        let raw: Vec<&str> = spec
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        if raw.is_empty()
            || raw
                .iter()
                .any(|t| matches!(t.to_ascii_lowercase().as_str(), "all" | "toutes" | "*"))
        {
            return Vec::new();
        }
        let mut resolved: Vec<String> = Vec::new();
        let mut push_uniq = |term: &str| {
            if !resolved.iter().any(|x| x == term) {
                resolved.push(term.to_string());
            }
        };
        for tok in raw {
            let tu = tok.to_ascii_uppercase();
            if tu == "DROM" {
                for z in &meta.zones {
                    let zu = z.term.to_ascii_uppercase();
                    if DROM_PREFIXES.iter().any(|p| zu.starts_with(p)) {
                        push_uniq(&z.term);
                    }
                }
                continue;
            }
            if tu == "METRO" {
                for z in &meta.zones {
                    let zu = z.term.to_ascii_uppercase();
                    if zu == "FXX" || (zu.starts_with('D') && !zu.starts_with("D97")) {
                        push_uniq(&z.term);
                    }
                }
                continue;
            }
            if let Some(z) = zone_map.get(&tu) {
                push_uniq(&z.term);
                continue;
            }
            if tu.len() <= 3 && tu.bytes().all(|b| b.is_ascii_digit()) {
                if let Ok(num) = tu.parse::<u32>() {
                    let cand = format!("D{num:03}");
                    if let Some(z) = zone_map.get(&cand) {
                        push_uniq(&z.term);
                        continue;
                    }
                }
            }
            if matches!(tu.as_str(), "2A" | "2B" | "02A" | "02B") {
                let tail = &tu[tu.len() - 2..];
                let cand = format!("D0{tail}");
                if let Some(z) = zone_map.get(&cand) {
                    push_uniq(&z.term);
                    continue;
                }
            }
            let low = tok.to_ascii_lowercase();
            for z in &meta.zones {
                if z.label.to_ascii_lowercase().contains(&low) {
                    push_uniq(&z.term);
                }
            }
        }
        resolved
    };

    if let Some(spec) = cli_zone {
        return Some(resolve_spec(spec));
    }

    println!(
        "\nAvailable territories / zones ({} total):",
        meta.zones.len()
    );
    if let Some(z) = zone_map.get("FRA") {
        println!("  - {:<8} : {}", "FRA", z.label);
    }
    if let Some(z) = zone_map.get("FXX") {
        println!("  - {:<8} : {}", "FXX", z.label);
    }
    if meta.zones.iter().any(|z| {
        DROM_PREFIXES
            .iter()
            .any(|p| z.term.to_ascii_uppercase().starts_with(p))
    }) {
        println!("  - {:<8} : French Overseas Territories (DROM/COM)", "DROM");
    }
    let dept_cnt = meta
        .zones
        .iter()
        .filter(|z| z.term.to_ascii_uppercase().starts_with('D'))
        .count();
    if dept_cnt >= 10 {
        println!(
            "  - {:<8} : Metropolitan France ({dept_cnt} departments / FXX)",
            "METRO"
        );
    }
    if meta.zones.len() <= 20 {
        for z in &meta.zones {
            println!("  - {:<8} : {}", z.term, z.label);
        }
    } else {
        let sample: Vec<&str> = meta
            .zones
            .iter()
            .take(12)
            .map(|z| z.term.as_str())
            .collect();
        println!(
            "  Example codes: {}... (or type a name: paris, alpes, lyon, 05, 75)",
            sample.join(", ")
        );
    }

    loop {
        let ans = prompt_line(
            "\nTarget zone(s) (e.g. FRA | FXX | D005,D075 | 05,75 | alpes | all | l=list all) [b=back]: ",
        )?;
        let low = ans.to_ascii_lowercase();
        if matches!(low.as_str(), "b" | "r" | "back" | "retour") {
            return None;
        }
        if matches!(low.as_str(), "l" | "list" | "liste") {
            for z in &meta.zones {
                println!("  {:<10} {}", z.term, z.label);
            }
            continue;
        }
        if ans.is_empty() || matches!(low.as_str(), "all" | "toutes" | "*") {
            return Some(Vec::new());
        }
        let picked = resolve_spec(&ans);
        if picked.is_empty() {
            println!("No zone matched '{ans}'. Type 'l' to list all available zones.");
            continue;
        }
        let preview: Vec<&str> = picked.iter().take(10).map(String::as_str).collect();
        let ellipsis = if picked.len() > 10 { "..." } else { "" };
        log_line(&format!(
            "{} zone(s) selected: {}{ellipsis}",
            picked.len(),
            preview.join(", ")
        ));
        return Some(picked);
    }
}

/// Filter sub-resources dynamically by Channel, Resolution, Theme, and Edition date.
#[allow(clippy::too_many_arguments)]
pub fn filter_subresources_interactive(
    entries: &[SubResourceEntry],
    category: &str,
    cli_channel: Option<&str>,
    cli_resolution: Option<&str>,
    cli_theme: Option<&str>,
    prefer_mnt_fmt: &str,
    all_editions: bool,
    existing_geotiff_dir: Option<&Path>,
    do_estimate: bool,
) -> Option<Vec<SubResourceEntry>> {
    let mut cur = entries.to_vec();
    if cur.is_empty() {
        return Some(cur);
    }

    // 1. Channel / sub-product (e.g. RVB vs IRC; MNT vs DST/SRC/TA)
    let mut channels: Vec<String> = cur
        .iter()
        .filter_map(|e| e.channel.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if channels.len() > 1 {
        if category == "mnt_altimetrie" && cli_channel.is_none() {
            let mnt_only: Vec<_> = cur
                .iter()
                .filter(|e| !matches!(e.channel.as_deref(), Some("DST" | "SRC" | "TA")))
                .cloned()
                .collect();
            if !mnt_only.is_empty() {
                cur = mnt_only;
                channels = cur
                    .iter()
                    .filter_map(|e| e.channel.clone())
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect();
            }
        }
        if channels.len() > 1 {
            let chosen_ch = if let Some(ch) = cli_channel {
                ch.to_ascii_uppercase()
            } else {
                channels.sort_by(|a, b| {
                    let ra = if matches!(a.as_str(), "RVB" | "MNT") {
                        0u8
                    } else {
                        1
                    };
                    let rb = if matches!(b.as_str(), "RVB" | "MNT") {
                        0u8
                    } else {
                        1
                    };
                    ra.cmp(&rb).then_with(|| a.cmp(b))
                });
                if do_estimate {
                    log_line("Estimating volumes per channel (latest edition)...");
                }
                let mut opts: Vec<String> = channels
                    .iter()
                    .map(|c| {
                        let sub: Vec<_> = cur
                            .iter()
                            .filter(|e| e.channel.as_deref() == Some(c.as_str()))
                            .cloned()
                            .collect();
                        let n_zones: HashSet<&str> = sub.iter().map(|e| e.zone.as_str()).collect();
                        let vol_s = if do_estimate {
                            let (eb, ex, ns, nt) = estimate_entries_volume(&sub, 3, true);
                            format!(" | {}", format_volume_estimate(eb, ex, ns, nt))
                        } else {
                            String::new()
                        };
                        let star = if matches!(c.as_str(), "RVB" | "MNT") {
                            "  * recommended"
                        } else {
                            ""
                        };
                        format!(
                            "{:<18} ({} zone(s), {} ed.{vol_s}){star}",
                            c,
                            n_zones.len(),
                            sub.len()
                        )
                    })
                    .collect();
                let all_idx = opts.len();
                opts.push("ALL                (all channels)".to_string());
                let idx = choose(&opts, "Channel / product type", true)?;
                if idx == all_idx {
                    "ALL".to_string()
                } else {
                    channels[idx].clone()
                }
            };
            if chosen_ch != "ALL" {
                let matched: Vec<_> = cur
                    .iter()
                    .filter(|e| e.channel.as_deref() == Some(chosen_ch.as_str()))
                    .cloned()
                    .collect();
                if !matched.is_empty() {
                    cur = matched;
                }
            }
        }
    }

    // 2. Spatial resolution (e.g. 15cm / 20cm / 50cm / 1m / 5m)
    let mut resolutions: Vec<String> = cur
        .iter()
        .filter_map(|e| e.resolution.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    resolutions.sort_by_key(|r| resolution_sort_key(r));
    if resolutions.len() > 1 {
        let chosen_res = if let Some(cr) = cli_resolution {
            if cr.eq_ignore_ascii_case("all") {
                "ALL".to_string()
            } else {
                normalize_resolution(cr)
            }
        } else {
            if do_estimate {
                log_line("Estimating volumes per resolution (latest edition)...");
            }
            let mut opts: Vec<String> = resolutions
                .iter()
                .map(|r| {
                    let sub: Vec<_> = cur
                        .iter()
                        .filter(|e| e.resolution.as_deref() == Some(r.as_str()))
                        .cloned()
                        .collect();
                    let n_zones: HashSet<&str> = sub.iter().map(|e| e.zone.as_str()).collect();
                    let vol_s = if do_estimate {
                        let (eb, ex, ns, nt) = estimate_entries_volume(&sub, 4, true);
                        format!(" | {}", format_volume_estimate(eb, ex, ns, nt))
                    } else {
                        String::new()
                    };
                    format!(
                        "{:<8} ({} zone(s), {} ed.{vol_s})",
                        r,
                        n_zones.len(),
                        sub.len()
                    )
                })
                .collect();
            let all_idx = opts.len();
            opts.push("ALL      (all resolutions)".to_string());
            let idx = choose(&opts, "Spatial resolution", true)?;
            if idx == all_idx {
                "ALL".to_string()
            } else {
                resolutions[idx].clone()
            }
        };
        if !chosen_res.eq_ignore_ascii_case("ALL") {
            let matched: Vec<_> = cur
                .iter()
                .filter(|e| {
                    e.resolution
                        .as_deref()
                        .is_some_and(|r| r.eq_ignore_ascii_case(&chosen_res))
                })
                .cloned()
                .collect();
            if !matched.is_empty() {
                cur = matched;
            }
        }
    }

    // 3. Vector theme (e.g. TOUSTHEMES vs BATI vs HYDROGRAPHIE)
    let mut themes: Vec<String> = cur
        .iter()
        .filter_map(|e| e.theme.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if themes.len() > 1 {
        let chosen_th = if let Some(ct) = cli_theme {
            ct.to_ascii_uppercase()
        } else {
            themes.sort_by(|a, b| {
                let ra = if a == "TOUSTHEMES" { 0u8 } else { 1 };
                let rb = if b == "TOUSTHEMES" { 0u8 } else { 1 };
                ra.cmp(&rb).then_with(|| a.cmp(b))
            });
            if do_estimate && themes.len() <= 10 {
                log_line("Estimating volumes per theme (latest edition)...");
            }
            let mut opts: Vec<String> = themes
                .iter()
                .map(|t| {
                    let sub: Vec<_> = cur
                        .iter()
                        .filter(|e| e.theme.as_deref() == Some(t.as_str()))
                        .cloned()
                        .collect();
                    let vol_s = if do_estimate && themes.len() <= 10 {
                        let (eb, ex, ns, nt) = estimate_entries_volume(&sub, 3, true);
                        format!(" | {}", format_volume_estimate(eb, ex, ns, nt))
                    } else {
                        String::new()
                    };
                    format!("{:<20} ({} deliveries{vol_s})", t, sub.len())
                })
                .collect();
            let all_idx = opts.len();
            opts.push("ALL                  (all themes)".to_string());
            let idx = choose(&opts, "Theme", true)?;
            if idx == all_idx {
                "ALL".to_string()
            } else {
                themes[idx].clone()
            }
        };
        if chosen_th != "ALL" {
            let matched: Vec<_> = cur
                .iter()
                .filter(|e| e.theme.as_deref() == Some(chosen_th.as_str()))
                .cloned()
                .collect();
            if !matched.is_empty() {
                cur = matched;
            }
        }
    }

    // 4. Edition deduplication (latest per zone by default)
    if !all_editions {
        let mut years: Vec<String> = cur
            .iter()
            .filter(|e| e.edition_date.len() >= 4)
            .map(|e| e.edition_date[..4].to_string())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        years.reverse();

        type GroupKey = (String, Option<String>, Option<String>, Option<String>);
        let make_groups =
            |items: &[SubResourceEntry]| -> BTreeMap<GroupKey, Vec<SubResourceEntry>> {
                let mut g: BTreeMap<GroupKey, Vec<SubResourceEntry>> = BTreeMap::new();
                for e in items {
                    let k = (
                        if e.zone.is_empty() {
                            e.title.clone()
                        } else {
                            e.zone.clone()
                        },
                        e.resolution.clone(),
                        e.channel.clone(),
                        e.theme.clone(),
                    );
                    g.entry(k).or_default().push(e.clone());
                }
                g
            };

        let mut grouped = make_groups(&cur);
        let has_dups = grouped.values().any(|v| v.len() > 1);
        let mut chosen_year: Option<String> = None;

        if has_dups && years.len() > 1 {
            let mut opts = vec![format!(
                "LATEST  - Latest edition per zone ({} delivery/deliveries, recommended)",
                grouped.len()
            )];
            let top_years: Vec<String> = years.iter().take(8).cloned().collect();
            for y in &top_years {
                let cnt = cur
                    .iter()
                    .filter(|e| e.edition_date.starts_with(y.as_str()))
                    .count();
                opts.push(format!(
                    "{y:<7} - Only {y} edition ({cnt} delivery/deliveries)"
                ));
            }
            let all_idx = opts.len();
            opts.push(format!(
                "ALL     - Keep all historical editions ({} deliveries)",
                cur.len()
            ));
            let idx = choose(&opts, "Edition / deduplication", true)?;
            if idx == all_idx {
                cur.sort_by(|a, b| a.title.cmp(&b.title));
                return Some(cur);
            }
            if idx > 0 {
                chosen_year = Some(top_years[idx - 1].clone());
            }
        }

        if let Some(ref y) = chosen_year {
            cur.retain(|e| e.edition_date.starts_with(y.as_str()));
            grouped = make_groups(&cur);
        }

        let mut existing_zones: HashSet<(Option<String>, String)> = HashSet::new();
        if category == "mnt_altimetrie" {
            if let Some(gdir) = existing_geotiff_dir.filter(|d| d.is_dir()) {
                if let Ok(rd) = std::fs::read_dir(gdir) {
                    for ent in rd.flatten() {
                        if ent.path().is_dir() {
                            let name = ent.file_name().to_string_lossy().into_owned();
                            let (_, er, _) = extract_facets_from_title(&name);
                            if let Some(z) = extract_zone_from_title(&name) {
                                existing_zones.insert((er, z.to_ascii_uppercase()));
                            }
                        }
                    }
                }
            }
        }

        let mut deduped = Vec::new();
        for ((z, res, _, _), cands) in grouped {
            if category == "mnt_altimetrie"
                && existing_zones.contains(&(res.clone(), z.to_ascii_uppercase()))
                && !cands
                    .iter()
                    .any(|c| existing_geotiff_dir.is_some_and(|d| d.join(&c.title).is_dir()))
            {
                continue;
            }
            let best = cands
                .into_iter()
                .max_by(|a, b| {
                    let score = |e: &SubResourceEntry| -> u8 {
                        if category != "mnt_altimetrie" {
                            return 0;
                        }
                        let up = format!("{} {}", e.title, e.fmt).to_ascii_uppercase();
                        let norm = if up.contains("TIF") {
                            "TIF"
                        } else if up.contains("ASC") {
                            "ASC"
                        } else {
                            ""
                        };
                        if norm.eq_ignore_ascii_case(prefer_mnt_fmt) {
                            1
                        } else {
                            0
                        }
                    };
                    score(a)
                        .cmp(&score(b))
                        .then_with(|| a.edition_date.cmp(&b.edition_date))
                        .then_with(|| a.title.cmp(&b.title))
                })
                .unwrap();
            deduped.push(best);
        }

        if deduped.len() < cur.len() {
            log_line(&format!(
                "Deduplicated editions/formats: {} -> {} delivery/deliveries kept",
                cur.len(),
                deduped.len()
            ));
        }
        cur = deduped;
    }

    cur.sort_by(|a, b| a.title.cmp(&b.title));
    Some(cur)
}

/// Expand preset keywords (`bati`, `hydro`, `transport`, `admin`) and comma-separated layer tokens.
pub fn expand_layer_selection(spec: &str) -> Vec<String> {
    let raw: Vec<String> = spec
        .split(',')
        .map(|t| t.trim().to_ascii_lowercase())
        .filter(|t| !t.is_empty())
        .collect();
    if raw.is_empty()
        || raw
            .iter()
            .any(|t| matches!(t.as_str(), "all" | "toutes" | "*"))
    {
        return Vec::new();
    }
    let mut expanded = Vec::new();
    for tok in raw {
        if let Some((_, preset_items)) = VECTOR_LAYER_PRESETS.iter().find(|(k, _)| *k == tok) {
            for &item in *preset_items {
                if !expanded.iter().any(|x| x == item) {
                    expanded.push(item.to_string());
                }
            }
        } else if !expanded.iter().any(|x| x == &tok) {
            expanded.push(tok);
        }
    }
    expanded
}

/// Interactive vector layer picker displaying exact `gpf_dl:length` byte sizes for each layer.
pub fn choose_layers_interactive(
    layer_sizes: &BTreeMap<String, Option<u64>>,
) -> Option<Vec<String>> {
    let available: Vec<String> = layer_sizes.keys().cloned().collect();
    println!(
        "\nAvailable vector layers ({} detected from API):",
        available.len()
    );
    for (idx, layer) in available.iter().enumerate() {
        println!(
            "  {:3}. {:<42} ({})",
            idx + 1,
            layer,
            format_bytes(layer_sizes[layer])
        );
    }

    println!("\nShortcuts:");
    for &(preset, items) in VECTOR_LAYER_PRESETS {
        let present: Vec<&str> = items
            .iter()
            .copied()
            .filter(|i| available.iter().any(|a| a == i || a.contains(i)))
            .collect();
        if !present.is_empty() {
            let tot: u64 = available
                .iter()
                .filter(|a| present.iter().any(|i| a.as_str() == *i || a.contains(i)))
                .filter_map(|a| layer_sizes[a])
                .sum();
            println!(
                "  - {:<10}: {}  (~{})",
                preset,
                present.join(", "),
                format_bytes(Some(tot))
            );
        }
    }
    let total_all: u64 = layer_sizes.values().filter_map(|&v| v).sum();
    println!(
        "  - {:<10}: all {} layers  ({})",
        "all",
        available.len(),
        format_bytes(Some(total_all))
    );

    loop {
        let raw = prompt_line(
            "\nLayer(s) to download (numbers/names/shortcuts comma-separated, e.g. bati | hydro | 1,4 | all) [b=back]: ",
        )?;
        let low = raw.to_ascii_lowercase();
        if raw.is_empty() || matches!(low.as_str(), "all" | "toutes" | "*") {
            return Some(Vec::new());
        }
        if matches!(low.as_str(), "b" | "r" | "back" | "retour") {
            return None;
        }

        let mut chosen: Vec<String> = Vec::new();
        let mut unknown: Vec<String> = Vec::new();
        for tok in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let tl = tok.to_ascii_lowercase();
            if let Some((_, preset_items)) = VECTOR_LAYER_PRESETS.iter().find(|(k, _)| *k == tl) {
                for &p in *preset_items {
                    for a in &available {
                        if (a == p || a.contains(p)) && !chosen.contains(a) {
                            chosen.push(a.clone());
                        }
                    }
                }
            } else if let Ok(num) = tok.parse::<usize>() {
                if num >= 1 && num <= available.len() {
                    let name = &available[num - 1];
                    if !chosen.contains(name) {
                        chosen.push(name.clone());
                    }
                } else {
                    unknown.push(tok.to_string());
                }
            } else {
                let matches: Vec<&String> = available
                    .iter()
                    .filter(|a| a.as_str() == tl || a.contains(&tl))
                    .collect();
                if matches.is_empty() {
                    unknown.push(tok.to_string());
                } else {
                    for m in matches {
                        if !chosen.contains(m) {
                            chosen.push(m.clone());
                        }
                    }
                }
            }
        }
        if !unknown.is_empty() {
            println!("Unrecognized layer(s): {}. Try again.", unknown.join(", "));
            continue;
        }
        if !chosen.is_empty() {
            let sel_bytes: u64 = chosen.iter().filter_map(|c| layer_sizes[c]).sum();
            log_line(&format!(
                "{} layer(s) selected ({}): {}",
                chosen.len(),
                format_bytes(Some(sel_bytes)),
                chosen.join(", ")
            ));
            return Some(chosen);
        }
    }
}
