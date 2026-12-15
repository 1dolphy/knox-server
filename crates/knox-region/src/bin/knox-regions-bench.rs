#![forbid(unsafe_code)]

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;

use knox_region::{run_regions_benchmark, verify_lockstep};

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut record_path: Option<PathBuf> = None;
    let mut warmup = 30usize;
    let mut measured = 120usize;
    let mut threads = vec![1, 2, 4, 8, 12];

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--record" => {
                i += 1;
                if i < args.len() {
                    record_path = Some(PathBuf::from(&args[i]));
                }
            }
            "--warmup" => {
                i += 1;
                if i < args.len() {
                    warmup = args[i].parse().unwrap_or(warmup);
                }
            }
            "--ticks" => {
                i += 1;
                if i < args.len() {
                    measured = args[i].parse().unwrap_or(measured);
                }
            }
            "--threads" => {
                i += 1;
                if i < args.len() {
                    let parsed: Vec<usize> = args[i]
                        .split(',')
                        .filter_map(|s| s.trim().parse().ok())
                        .filter(|&n| n > 0)
                        .collect();
                    if !parsed.is_empty() {
                        threads = parsed;
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }

    match verify_lockstep(8, 80) {
        Ok(tr) => println!(
            "Lockstep Replay PASS (8T == 1T across {} ticks, final_entities={}, final_hash=0x{:016x})",
            tr.tick_hashes.len(),
            tr.final_entities,
            tr.tick_hashes.last().copied().unwrap_or(0)
        ),
        Err(e) => {
            eprintln!("Lockstep Replay FAILED: {e}");
            return ExitCode::FAILURE;
        }
    }

    let rows = match run_regions_benchmark(&threads, warmup, measured) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("Regions benchmark FAILED: {e}");
            return ExitCode::FAILURE;
        }
    };

    println!("\nKnox Dynamic Region-Actor Scaling Benchmark (64 regions, 150 bodies/region, {measured} ticks):");
    println!(
        "  {:>7} {:>12} {:>12} {:>14} {:>10} {:>10}",
        "Threads", "MSPT mean", "MSPT p99", "Barrier mean", "Speed-up", "Entities"
    );
    for r in &rows {
        println!(
            "  {:>7} {:>9.3} ms {:>9.3} ms {:>11.3} ms {:>9.2}x {:>10}",
            r.threads, r.mspt_mean_ms, r.mspt_p99_ms, r.barrier_mean_ms, r.speedup, r.final_entities
        );
    }
    if let Some(first) = rows.first() {
        println!(
            "  All thread counts bit-identical every tick: final_hash=0x{:016x}",
            first.final_hash
        );
    }

    if let Some(path) = record_path {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let mut json = String::from("{\n  \"benchmark\": \"knox-region-scaling\",\n  \"regions\": 64,\n  \"bodies_per_region\": 150,\n  \"rows\": [\n");
        for (idx, r) in rows.iter().enumerate() {
            json.push_str(&format!(
                "    {{\"threads\": {}, \"mspt_mean_ms\": {:.3}, \"mspt_p99_ms\": {:.3}, \"barrier_mean_ms\": {:.3}, \"speedup\": {:.2}, \"final_entities\": {}, \"final_hash\": \"0x{:016x}\"}}{}\n",
                r.threads,
                r.mspt_mean_ms,
                r.mspt_p99_ms,
                r.barrier_mean_ms,
                r.speedup,
                r.final_entities,
                r.final_hash,
                if idx + 1 < rows.len() { "," } else { "" }
            ));
        }
        json.push_str("  ]\n}\n");
        if let Err(e) = fs::write(&path, json) {
            eprintln!("failed to write {}: {e}", path.display());
            return ExitCode::FAILURE;
        }
        println!("Recorded baseline -> {}", path.display());
    }

    ExitCode::SUCCESS
}
