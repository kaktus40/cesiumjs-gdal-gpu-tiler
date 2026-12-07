//! Interactive configuration wizard (`cesium-tiler init`) generating a didactic
//! `cesium-tiler.toml` tailored to the detected host hardware.

use crate::config::TinConfig;
use crate::hardware::{detect_disk_space_gib, existing_ancestor, HardwareProfile, ResourceProfile};
use anyhow::{Context, Result};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Run the interactive (or `--non-interactive`) configuration wizard and write
/// `cesium-tiler.toml` at `output_path`.
///
/// Parameters:
/// - `output_path`: destination TOML file path.
/// - `preset_profile`: optional [`ResourceProfile`] override (defaults to `Workstation`).
/// - `non_interactive`: when `true`, skips stdin prompts and writes recommended defaults.
pub fn run_init_wizard(
    output_path: &Path,
    preset_profile: Option<ResourceProfile>,
    non_interactive: bool,
) -> Result<()> {
    let initial_probe = Path::new(".");
    let mut hw = HardwareProfile::detect(initial_probe);
    hw.print_report();

    let default_profile = preset_profile.unwrap_or(ResourceProfile::Workstation);
    let mut cfg = TinConfig::recommended_for_host(&hw, default_profile);

    if !non_interactive {
        println!("\nInteractive configuration wizard (press Enter to accept [default]):\n");

        // Step 1: GPU / Compute backend
        if hw.adapters.is_empty() {
            println!("[1/5] Compute backend: No GPU detected -> using CPU-only mode.");
            cfg.cpu_only = true;
            cfg.gpu_adapter = None;
        } else {
            println!("[1/5] Compute backend / GPU selection:");
            for (i, a) in hw.adapters.iter().enumerate() {
                println!("      [{i}] {} ({}, {})", a.name, a.device_type, a.backend);
            }
            println!("      [a] Auto-select highest-performance GPU");
            println!("      [c] CPU-only (disable GPU)");
            let def_choice = hw
                .preferred_gpu_index()
                .map(|i| i.to_string())
                .unwrap_or_else(|| "a".to_string());
            let ans = prompt_line(
                "      Choose GPU index, 'a' (auto), or 'c' (cpu)",
                &def_choice,
            )?;
            match ans.trim().to_ascii_lowercase().as_str() {
                "c" | "cpu" => {
                    cfg.cpu_only = true;
                    cfg.gpu_adapter = None;
                }
                "a" | "auto" => {
                    cfg.cpu_only = false;
                    cfg.gpu_adapter = None;
                }
                num => {
                    if let Ok(idx) = num.parse::<usize>() {
                        if idx < hw.adapters.len() {
                            cfg.cpu_only = false;
                            cfg.gpu_adapter = Some(hw.adapters[idx].name.clone());
                        } else {
                            println!("      (Index out of range -> keeping auto-select)");
                            cfg.cpu_only = false;
                            cfg.gpu_adapter = None;
                        }
                    } else {
                        cfg.cpu_only = false;
                        cfg.gpu_adapter = Some(ans.trim().to_string());
                    }
                }
            }
        }

        // Step 2: Resource allocation profile
        let cores = hw.logical_cores;
        println!("\n[2/5] Resource allocation (work alongside vs full machine saturation):");
        println!(
            "      [1] workstation : leave headroom for desktop work (workers={}, gdal_readers={}, low_priority=true, gpu_yield=2ms)",
            cores.saturating_sub(2).max(1),
            (cores / 4).clamp(1, 4)
        );
        println!(
            "      [2] balanced    : fast with 1 spare core (workers={}, gdal_readers={}, low_priority=false, gpu_yield=0ms)",
            cores.saturating_sub(1).max(1),
            (cores / 2).clamp(1, 4)
        );
        println!(
            "      [3] dedicated   : 100% capacity / headless server (workers={}, gdal_readers={}, low_priority=false, gpu_yield=0ms)",
            cores,
            (cores / 2).clamp(2, 8)
        );
        println!("      [4] custom      : set each resource parameter manually");
        let def_prof = match default_profile {
            ResourceProfile::Workstation => "1",
            ResourceProfile::Balanced => "2",
            ResourceProfile::Dedicated => "3",
            ResourceProfile::Custom => "4",
        };
        let prof_ans = prompt_line("      Choose resource profile [1-4]", def_prof)?;
        match prof_ans.trim().to_ascii_lowercase().as_str() {
            "1" | "workstation" => cfg.apply_profile(ResourceProfile::Workstation, &hw),
            "2" | "balanced" => cfg.apply_profile(ResourceProfile::Balanced, &hw),
            "3" | "dedicated" => cfg.apply_profile(ResourceProfile::Dedicated, &hw),
            "4" | "custom" => {
                cfg.profile = ResourceProfile::Custom;
                let w = prompt_line(
                    "      CPU worker threads (0 = auto)",
                    &cfg.workers.unwrap_or(0).to_string(),
                )?;
                cfg.workers = match w.trim().parse::<usize>().unwrap_or(0) {
                    0 => None,
                    n => Some(n),
                };
                let r = prompt_line(
                    "      GDAL reader threads (0 = auto)",
                    &cfg.gdal_readers.unwrap_or(0).to_string(),
                )?;
                cfg.gdal_readers = match r.trim().parse::<usize>().unwrap_or(0) {
                    0 => None,
                    n => Some(n),
                };
                let b = prompt_line(
                    "      GPU super-tile batch size (64 or 256)",
                    &cfg.batch_size.to_string(),
                )?;
                cfg.batch_size = b.trim().parse::<usize>().unwrap_or(256);
                let lp = prompt_line(
                    "      Low OS CPU/IO priority? (y/n)",
                    if cfg.low_priority { "y" } else { "n" },
                )?;
                cfg.low_priority =
                    lp.trim().eq_ignore_ascii_case("y") || lp.trim().eq_ignore_ascii_case("true");
                let yms = prompt_line(
                    "      GPU yield pause between super-tiles in ms (0..20)",
                    &cfg.gpu_yield_ms.to_string(),
                )?;
                cfg.gpu_yield_ms = yms.trim().parse::<u64>().unwrap_or(0);
            }
            _ => cfg.apply_profile(default_profile, &hw),
        }

        // Step 3: Default output directory & container format
        println!("\n[3/5] Default output directory & container format:");
        let out_dir = prompt_line("      Default output directory", &cfg.output_dir)?;
        if !out_dir.trim().is_empty() {
            cfg.output_dir = out_dir.trim().to_string();
        }
        let probe = existing_ancestor(Path::new(&cfg.output_dir));
        let (free_g, tot_g) = detect_disk_space_gib(&probe);
        hw.disk_path = PathBuf::from(&cfg.output_dir);
        hw.disk_free_gib = free_g;
        hw.disk_total_gib = tot_g;
        if let Some(f) = free_g {
            println!(
                "      -> Available space on '{}': {:.1} GiB",
                cfg.output_dir, f
            );
        }

        let fmt = prompt_line("      Default storage format (sqlite / dir)", &cfg.format)?;
        if fmt.trim().eq_ignore_ascii_case("dir") {
            cfg.format = "dir".to_string();
        } else {
            cfg.format = "sqlite".to_string();
        }

        // Step 4: Terrain quality & vertical datum
        println!("\n[4/5] Terrain quality & geoid defaults:");
        let err = prompt_line(
            "      Max vertical error at z_max in meters (e.g. 0.5, 1.0, 1.5)",
            &format!("{:.1}", cfg.max_error),
        )?;
        if let Ok(v) = err.trim().parse::<f32>() {
            if v > 0.0 {
                cfg.max_error = v;
            }
        }
        let ab = prompt_line(
            "      Enable 1D adaptive borders (3x-5x smaller archives)? (y/n)",
            if cfg.adaptive_borders { "y" } else { "n" },
        )?;
        cfg.adaptive_borders =
            !ab.trim().eq_ignore_ascii_case("n") && !ab.trim().eq_ignore_ascii_case("false");

        let vd = prompt_line(
            "      Vertical datum (wgs84 for CesiumJS / preserve raw heights)",
            &cfg.vertical_datum,
        )?;
        if vd.trim().eq_ignore_ascii_case("preserve") {
            cfg.vertical_datum = "preserve".to_string();
        } else {
            cfg.vertical_datum = "wgs84".to_string();
        }

        let ma = prompt_line(
            "      Extension 4 metadata availability cadence (10 recommended, 0 disables)",
            &cfg.metadata_availability.unwrap_or(0).to_string(),
        )?;
        cfg.metadata_availability = match ma.trim().parse::<u8>().unwrap_or(10) {
            0 => None,
            v => Some(v),
        };

        // Step 5: Embedded HTTP server defaults
        println!("\n[5/5] Embedded HTTP server & viewer defaults:");
        let host = prompt_line(
            "      Server bind host (127.0.0.1 local / 0.0.0.0 LAN)",
            &cfg.host,
        )?;
        if !host.trim().is_empty() {
            cfg.host = host.trim().to_string();
        }
        let port = prompt_line("      Server port", &cfg.port.to_string())?;
        if let Ok(p) = port.trim().parse::<u16>() {
            cfg.port = p;
        }
    } else {
        let probe = existing_ancestor(Path::new(&cfg.output_dir));
        let (free_g, tot_g) = detect_disk_space_gib(&probe);
        hw.disk_path = PathBuf::from(&cfg.output_dir);
        hw.disk_free_gib = free_g;
        hw.disk_total_gib = tot_g;
    }

    if let Some(parent) = output_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let toml_text = cfg.render_didactic_toml(&hw);
    std::fs::write(output_path, &toml_text).with_context(|| {
        format!(
            "Failed to write configuration file '{}'",
            output_path.display()
        )
    })?;

    println!("\nConfiguration written to '{}'.", output_path.display());
    println!(
        "  Profile  : {} (workers={:?}, gdal_readers={:?}, low_priority={}, gpu_yield={}ms)",
        cfg.profile.as_str(),
        cfg.workers,
        cfg.gdal_readers,
        cfg.low_priority,
        cfg.gpu_yield_ms
    );
    println!(
        "  Compute  : {}",
        if cfg.cpu_only {
            "CPU-only".to_string()
        } else {
            format!("GPU ({})", cfg.gpu_adapter.as_deref().unwrap_or("auto"))
        }
    );
    println!("  Output   : {} (format={})", cfg.output_dir, cfg.format);
    println!("\nUsage:");
    println!("  `cesium-tiler` automatically loads `./cesium-tiler.toml` when present (or pass `--config <path>`).");
    println!("  Any CLI flag overrides the file for that single run, e.g.:");
    println!(
        "    cesium-tiler build -i ./dem/ -o {}/terrain.sqlite --max-zoom 17 --no-low-priority",
        cfg.output_dir
    );

    Ok(())
}

/// Prompt the user on stdout for one line, returning `default` if the input is empty.
fn prompt_line(label: &str, default: &str) -> Result<String> {
    print!("{label} [{default}]: ");
    io::stdout().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    let trimmed = line.trim();
    if trimmed.is_empty() {
        Ok(default.to_string())
    } else {
        Ok(trimmed.to_string())
    }
}
