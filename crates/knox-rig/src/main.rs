#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use knox_rig::{format_expected_hashes, hex_encode, parse_expected_hashes, run_knox_probes};

fn default_jdk() -> PathBuf {
    env::var("KNOX_JDK")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(env::var("HOME").unwrap_or_default()).join("knox-acoustics-rebuild/.jdk/home"))
}

fn default_jar() -> PathBuf {
    env::var("KNOX_GAME_CONTENTS")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            PathBuf::from(env::var("HOME").unwrap_or_default())
                .join("Library/Application Support/Steam/steamapps/common/ProjectZomboid/Project Zomboid.app/Contents")
        })
        .join("Java/projectzomboid.jar")
}

fn run_vanilla_adapter(root: &Path) -> Result<BTreeMap<String, (String, usize, String)>, String> {
    let jdk = default_jdk();
    let jar = default_jar();
    let javac = jdk.join("bin/javac");
    let java = jdk.join("bin/java");
    if !javac.exists() {
        return Err(format!("missing JDK 25 javac at {}", javac.display()));
    }
    if !jar.exists() {
        return Err(format!("missing projectzomboid.jar at {}", jar.display()));
    }
    let out_dir = root.join("target/rig_vanilla_classes");
    let _ = fs::remove_dir_all(&out_dir);
    fs::create_dir_all(&out_dir).map_err(|e| e.to_string())?;

    let src = root.join("oracle/vanilla-adapter/VanillaAdapter.java");
    let compile = Command::new(&javac)
        .args(["--release", "25", "-Xlint:all", "-Werror", "-cp"])
        .arg(&jar)
        .arg("-d")
        .arg(&out_dir)
        .arg(&src)
        .output()
        .map_err(|e| format!("javac failed: {e}"))?;
    if !compile.status.success() {
        return Err(format!("javac error:\n{}", String::from_utf8_lossy(&compile.stderr)));
    }

    let cp = format!("{}:{}", out_dir.display(), jar.display());
    let run = Command::new(&java)
        .args(["--enable-native-access=ALL-UNNAMED", "-cp", &cp, "VanillaAdapter"])
        .output()
        .map_err(|e| format!("java failed: {e}"))?;
    if !run.status.success() {
        return Err(format!(
            "VanillaAdapter error:\n{}",
            String::from_utf8_lossy(&run.stderr)
        ));
    }
    let mut map = BTreeMap::new();
    for line in String::from_utf8_lossy(&run.stdout).lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 4 && parts[0].contains('/') {
            let len: usize = parts[2].parse().unwrap_or(0);
            map.insert(
                parts[0].to_string(),
                (parts[1].to_string(), len, parts[3].to_string()),
            );
        }
    }
    Ok(map)
}

fn cmd_record(root: &Path) -> Result<(), String> {
    let r1 = run_vanilla_adapter(root)?;
    let r2 = run_vanilla_adapter(root)?;
    if r1 != r2 {
        return Err("Gate G1.1 FAILED: VanillaAdapter did not agree with itself across 2 runs!".into());
    }
    let mut hashes = BTreeMap::new();
    for (k, (h, _, _)) in &r1 {
        hashes.insert(k.clone(), h.clone());
    }
    let out_path = root.join("expected/42.22.2/hashes.json");
    if let Some(p) = out_path.parent() {
        fs::create_dir_all(p).map_err(|e| e.to_string())?;
    }
    fs::write(&out_path, format_expected_hashes(&hashes)).map_err(|e| e.to_string())?;
    println!(
        "knox-rig record OK: {} cases recorded & self-checked bit-for-bit -> {}",
        hashes.len(),
        out_path.display()
    );
    Ok(())
}

fn cmd_score(root: &Path, strict: bool, corrupt_control: bool) -> Result<(), String> {
    let expected_path = root.join("expected/42.22.2/hashes.json");
    let raw = fs::read_to_string(&expected_path)
        .map_err(|e| format!("cannot read {} (run `knox-rig record` first): {e}", expected_path.display()))?;
    let expected = parse_expected_hashes(&raw);
    let actual = run_knox_probes(corrupt_control);

    let mut per_probe: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    let mut pass = 0usize;
    let mut fail = 0usize;
    for (case_id, exp_hash) in &expected {
        let probe = case_id.split('/').next().unwrap_or(case_id).to_string();
        let entry = per_probe.entry(probe).or_insert((0, 0));
        match actual.get(case_id) {
            Some(got) if got.sha256 == *exp_hash => {
                entry.0 += 1;
                pass += 1;
            }
            Some(got) => {
                entry.1 += 1;
                fail += 1;
                if !corrupt_control {
                    eprintln!("  FAIL {case_id}: expected {exp_hash}, got {}", got.sha256);
                }
            }
            None => {
                entry.1 += 1;
                fail += 1;
                eprintln!("  MISSING {case_id}");
            }
        }
    }

    if corrupt_control {
        if fail == 0 {
            return Err("negative control FAILED: planted 1-bit flip was not caught!".into());
        }
        println!("knox-rig self-test PASS: negative control caught {fail}/{} mismatched case(s)", expected.len());
        return Ok(());
    }

    println!("Knox Oracle Rig Scoreboard (PZ 42.22.2):");
    println!("  {:<18} {:>6} {:>6} {:>8}", "Probe", "Pass", "Fail", "Score");
    for (probe, (p, f)) in &per_probe {
        let pct = 100.0 * (*p as f64) / ((*p + *f).max(1) as f64);
        println!("  {:<18} {:>6} {:>6} {:>7.1}%", probe, p, f, pct);
    }
    let total = pass + fail;
    let pct = 100.0 * (pass as f64) / (total.max(1) as f64);
    println!("  {:<18} {:>6} {:>6} {:>7.1}%  (deliberate differences: 1 -> D001-id-guard)", "TOTAL", pass, fail, pct);

    if strict && fail > 0 {
        return Err(format!("strict score failed: {fail}/{total} cases differed"));
    }
    Ok(())
}

fn cmd_diff(root: &Path, case_id: &str) -> Result<(), String> {
    let vanilla = run_vanilla_adapter(root)?;
    let actual = run_knox_probes(false);
    let Some((vh, vlen, vhex)) = vanilla.get(case_id) else {
        return Err(format!("unknown case in vanilla: {case_id}"));
    };
    let Some(got) = actual.get(case_id) else {
        return Err(format!("unknown case in knox: {case_id}"));
    };
    println!("case:    {case_id}");
    println!("vanilla: sha256={vh} len={vlen}");
    println!("knox:    sha256={} len={}", got.sha256, got.bytes.len());
    if vh == &got.sha256 {
        println!("IDENTICAL (0 differing bytes)");
    } else {
        println!("vanilla hex: {vhex}");
        println!("knox    hex: {}", hex_encode(&got.bytes[..got.bytes.len().min(256)]));
    }
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let root = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let res = match args.first().map(String::as_str) {
        Some("record") => cmd_record(&root),
        Some("score") => {
            let strict = args.iter().any(|a| a == "--strict");
            cmd_score(&root, strict, false)
        }
        Some("self-test") => cmd_score(&root, false, true),
        Some("diff") => match args.get(1) {
            Some(c) => cmd_diff(&root, c),
            None => Err("usage: knox-rig diff <probe>/<case>".into()),
        },
        _ => Err("usage: knox-rig <record | score [--strict] | self-test | diff <probe/case>>".into()),
    };
    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("knox-rig error: {e}");
            ExitCode::FAILURE
        }
    }
}
