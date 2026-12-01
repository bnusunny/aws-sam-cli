//! M2 harness: `cargo run -p sam-cli --example m2 -- check [--docker] [--finch] [FILTER]` runs every
//! case in `tests/m2/cases` against the sam-rs binary and prints both readings,
//! `COMMANDS WORKING (strict) n / 37` and `COMMANDS CORE PATH m / 37` (see `harness::report`);
//! `record [FILTER]` regenerates `expected.json` from Python sam 1.174.1 (run it under
//! `unshare -rn`, see `tests/m2/oracle.sh`). See `tests/m2/harness.rs` for the case format.
//!
//! r16: `check` runs the Docker and Finch cases one at a time in case order, beside a pool of
//! `M2_JOBS` workers (default `min(8, nproc)`; `1` runs every case serially, as before) for
//! the rest, and prints its report in case order whatever the completion order. It also
//! prints a timing summary and writes `<M2_RECORD_PREFIX>-timings.tsv`, `-verdicts.txt` and
//! `-details.txt` (default prefix `target/<profile>/m2-run`).

#[path = "../tests/m2/harness.rs"]
mod harness;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use harness::{Outcome, Side};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mode = args.first().map(String::as_str).unwrap_or("check");
    let docker = args.iter().any(|a| a == "--docker");
    // r11: Finch cases (the real finch-daemon at harness::FINCH_SOCKET).
    let finch = args.iter().any(|a| a == "--finch");
    let filter = args.iter().skip(1).find(|a| !a.starts_with("--")).cloned();
    let cases: Vec<_> = harness::cases()
        .into_iter()
        .filter(|c| filter.as_ref().is_none_or(|f| c.id.contains(f.as_str())))
        .collect();
    match mode {
        "record" => record(&cases, docker, finch),
        "check" => std::process::exit(check(&cases, docker, finch)),
        "show-rs" => show_rs(&cases, docker, finch),
        "show-py" => show_py(&cases),
        other => {
            eprintln!("unknown mode {other}: use check, record, show-rs or show-py");
            std::process::exit(2);
        }
    }
}

/// The sam-rs binary under test, and the header line naming it when `SAM_RS_BIN` overrides
/// it (r12: e.g. a static musl release binary from `make release-musl`; validated and shown,
/// see `harness::sam_rs_bin`). Exits 2 on a refused override.
fn bin() -> (PathBuf, Option<String>) {
    let exe = std::env::current_exe().expect("current exe");
    // target/<profile>/examples/m2 -> target/<profile>/sam
    let default = exe
        .parent()
        .and_then(|p| p.parent())
        .map(|p| p.join("sam"))
        .expect("target dir");
    match harness::sam_rs_bin(std::env::var_os("SAM_RS_BIN").as_deref(), default) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    }
}

fn check(cases: &[harness::Case], docker: bool, finch: bool) -> i32 {
    let (bin, header) = bin();
    if let Some(h) = &header {
        print!("{h}");
    }
    if !bin.exists() {
        eprintln!(
            "{} not built: run `cargo build -p sam-cli` first",
            bin.display()
        );
        return 2;
    }
    let jobs = match jobs() {
        Ok(j) => j,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let t0 = std::time::SystemTime::now();
    let wall = std::time::Instant::now();
    let timed = run_all(cases, &bin, docker, finch, jobs, wall);
    let (mut outcomes, times): (Vec<_>, Vec<_>) = timed.into_iter().unzip();
    // Review r16 F4: a host- or daemon-wide guard failure names every case that overlapped it.
    let ids: Vec<String> = cases.iter().map(|c| c.id.clone()).collect();
    let windows: Vec<_> = times.iter().map(|t| (t.start, t.start + t.total)).collect();
    harness::note_overlaps(&ids, &mut outcomes, &windows, jobs);
    let results: Vec<_> = cases.iter().cloned().zip(outcomes).collect();
    // Every container a sam-rs process of this run created must be gone by now, whatever
    // the case (a leak outside `count_containers` cases, or a create that failed client-side).
    let mut leaked = Vec::new();
    for (on, daemon) in [(docker, false), (finch, true)] {
        if on {
            match harness::own_leaked_containers(t0, daemon) {
                Ok(l) => leaked.extend(l),
                Err(e) => leaked.push(format!("could not list containers: {e}")),
            }
        }
    }
    // Review r13 m2: likewise every image tagged with this process's run token.
    let mut leaked_images = Vec::new();
    for (on, daemon) in [(docker, false), (finch, true)] {
        if on {
            match harness::own_leaked_images(daemon) {
                Ok(l) => leaked_images.extend(l),
                Err(e) => leaked_images.push(format!("could not list images: {e}")),
            }
        }
    }
    // Flag parity (criterion a) against the checked-in click tree of sam 1.174.1.
    let dump_path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/click-tree-1.174.1.json");
    let dump: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&dump_path).expect("click tree dump"))
            .expect("click tree dump is JSON");
    let parity = sam_cli::parity::compare(
        &sam_cli::parity::python_tree(&dump),
        &sam_cli::parity::rust_tree(),
    );
    let leaves: Vec<harness::Leaf> = sam_cli::spec::leaves()
        .map(|l| {
            let name = l.path.join(" ");
            let tag = format!("`sam {name}`");
            harness::Leaf {
                flags_ok: !parity.differences.iter().any(|d| d.starts_with(&tag)),
                implemented: sam_cli::commands::is_implemented(l.path),
                refused: sam_cli::commands::refused_modes(l.path)
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
                name,
            }
        })
        .collect();
    let mut reading = harness::report(&leaves, &results, &harness::required_coverage());
    if let Some(h) = header {
        reading.text.insert_str(0, &h);
    }
    print!("{}", reading.text);
    if !leaked.is_empty() {
        println!(
            "LEAKED CONTAINERS {} (sam-rs processes of this run left them; removed now):",
            leaked.len()
        );
        for l in &leaked {
            println!("  {l}");
        }
    }
    if !leaked_images.is_empty() {
        println!(
            "LEAKED IMAGES {} (tagged with this run's token; removed now):",
            leaked_images.len()
        );
        for l in &leaked_images {
            println!("  {l}");
        }
    }
    // Exit 1 only when a case's outcome contradicts its markers (an unmarked failure).
    let unexpected = results
        .iter()
        .filter(|r| !matches!(r.1, Outcome::Skip(_)))
        .any(|r| harness::as_expected(&r.0, &r.1).is_err());
    print!("{}", timing_summary(&results, &times, wall.elapsed(), jobs));
    match write_records(&record_prefix(), &results, &times) {
        Ok(paths) => println!("M2 TIMING records: {}", paths.join(", ")),
        Err(e) => println!("M2 TIMING records not written: {e}"),
    }
    i32::from(unexpected || !leaked.is_empty() || !leaked_images.is_empty())
}

/// r16: one case's wall time and its [`harness::take_phases`] breakdown.
struct CaseTime {
    /// Review r16 F4: when the case started, from the start of the run.
    start: Duration,
    total: Duration,
    phases: BTreeMap<&'static str, Duration>,
}

impl CaseTime {
    fn phase(&self, p: &str) -> Duration {
        self.phases.get(p).copied().unwrap_or_default()
    }
    /// The harness's own work: the total less every recorded phase.
    fn harness(&self) -> Duration {
        self.total
            .saturating_sub(self.phases.values().copied().sum::<Duration>())
    }
}

/// The recorded phases, in report order (the side, then the guards and daemon work).
const PHASES: [&str; 7] = [
    harness::PHASE_RS,
    harness::PHASE_PY,
    harness::PHASE_PREFLIGHT,
    harness::PHASE_HOME_GUARD,
    harness::PHASE_PULL_GUARD,
    harness::PHASE_DAEMON,
    harness::PHASE_SIGNAL,
];

/// r16: how many cases outside the daemon lane run at once: `M2_JOBS` (a positive integer),
/// else `min(8, available parallelism)`. `1` is the serial run, exactly as before.
fn jobs() -> Result<usize, String> {
    match std::env::var("M2_JOBS") {
        Ok(v) => match v.trim().parse::<usize>() {
            Ok(n) if n > 0 => Ok(n),
            _ => Err(format!(
                "M2_JOBS={v} refused: give a positive integer (1 = serial)"
            )),
        },
        Err(_) => Ok(std::thread::available_parallelism().map_or(1, |n| n.get().min(8))),
    }
}

/// Every case's outcome and time, in case order.
///
/// `jobs == 1`: one after another on this thread, as before r16. Otherwise the daemon-lane
/// cases ([`harness::Case::daemon_lane`]: Docker, Finch, and any case that drives the daemon)
/// run one at a time in case order on one thread, while `jobs` worker threads take the other
/// cases (each in its own temp dir, HOME, TMPDIR, fakes and ports, see `harness::run_case`).
/// Results land in their case's slot, so the report and records read the same whatever the
/// completion order.
fn run_all(
    cases: &[harness::Case],
    bin: &Path,
    docker: bool,
    finch: bool,
    jobs: usize,
    t0: Instant,
) -> Vec<(Outcome, CaseTime)> {
    if jobs <= 1 {
        return cases
            .iter()
            .map(|c| timed_check(c, bin, docker, finch, t0))
            .collect();
    }
    let slots: Vec<std::sync::Mutex<Option<(Outcome, CaseTime)>>> =
        cases.iter().map(|_| std::sync::Mutex::new(None)).collect();
    let (lane, pool): (Vec<usize>, Vec<usize>) =
        (0..cases.len()).partition(|&i| cases[i].daemon_lane());
    let next = std::sync::atomic::AtomicUsize::new(0);
    let run = |i: usize| {
        let r = timed_check(&cases[i], bin, docker, finch, t0);
        *slots[i].lock().unwrap_or_else(|e| e.into_inner()) = Some(r);
    };
    // The main thread's stack size for every runner (spawned threads default to 2 MiB).
    const STACK: usize = 8 << 20;
    std::thread::scope(|s| {
        std::thread::Builder::new()
            .name("m2-daemon-lane".into())
            .stack_size(STACK)
            .spawn_scoped(s, || lane.iter().for_each(|&i| run(i)))
            .expect("spawn the daemon lane");
        for w in 0..jobs.min(pool.len()) {
            std::thread::Builder::new()
                .name(format!("m2-worker-{w}"))
                .stack_size(STACK)
                .spawn_scoped(s, || loop {
                    let k = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    match pool.get(k) {
                        Some(&i) => run(i),
                        None => break,
                    }
                })
                .expect("spawn an m2 worker");
        }
    });
    slots
        .into_iter()
        .map(|s| {
            s.into_inner()
                .unwrap_or_else(|e| e.into_inner())
                .expect("every case ran")
        })
        .collect()
}

/// [`harness::check_with`], timed on this thread.
fn timed_check(
    c: &harness::Case,
    bin: &Path,
    docker: bool,
    finch: bool,
    t0: Instant,
) -> (Outcome, CaseTime) {
    harness::take_phases();
    let t = Instant::now();
    let start = t.duration_since(t0);
    let o = harness::check_with(c, bin, docker, finch);
    let total = t.elapsed();
    (
        o,
        CaseTime {
            start,
            total,
            phases: harness::take_phases(),
        },
    )
}

/// `docker`, `finch` or `other` (no container daemon).
fn kind(c: &harness::Case) -> &'static str {
    if c.finch() {
        "finch"
    } else if c.docker() {
        "docker"
    } else {
        "other"
    }
}

fn secs(d: Duration) -> String {
    format!("{:.1}", d.as_secs_f64())
}

/// The per-case verdict: the outcome, and whether it is what the case's markers say (the
/// list two runs must agree on).
fn verdict(c: &harness::Case, o: &Outcome) -> String {
    let outcome = match o {
        Outcome::Pass => "PASS",
        Outcome::Fail(_) => "FAIL",
        Outcome::Skip(_) => "SKIP",
    };
    let fits = match harness::as_expected(c, o) {
        Ok(()) => "expected",
        Err(_) => "UNEXPECTED",
    };
    format!("{}\t{outcome}\t{fits}", c.id)
}

/// The end-of-run timing summary: wall time, time per kind and phase, the 20 slowest cases.
fn timing_summary(
    results: &[(harness::Case, Outcome)],
    times: &[CaseTime],
    wall: Duration,
    jobs: usize,
) -> String {
    let mut out = String::new();
    let sum: Duration = times.iter().map(|t| t.total).sum();
    out.push_str(&format!(
        "M2 TIMING wall {} s, case time summed {} s, {} cases, M2_JOBS {jobs}\n",
        secs(wall),
        secs(sum),
        times.len()
    ));
    out.push_str(&format!(
        "M2 TIMING {:<7} {:>5} {:>8} {}  {:>8}\n",
        "kind",
        "cases",
        "total_s",
        PHASES
            .iter()
            .map(|p| format!("{:>10}", format!("{p}_s")))
            .collect::<String>(),
        "harness_s"
    ));
    for k in ["docker", "finch", "other"] {
        let ts: Vec<&CaseTime> = results
            .iter()
            .zip(times)
            .filter(|(r, _)| kind(&r.0) == k)
            .map(|(_, t)| t)
            .collect();
        let total: Duration = ts.iter().map(|t| t.total).sum();
        let phases: String = PHASES
            .iter()
            .map(|p| format!("{:>10}", secs(ts.iter().map(|t| t.phase(p)).sum())))
            .collect();
        let harness: Duration = ts.iter().map(|t| t.harness()).sum();
        out.push_str(&format!(
            "M2 TIMING {k:<7} {:>5} {:>8} {phases}  {:>8}\n",
            ts.len(),
            secs(total),
            secs(harness)
        ));
    }
    let mut order: Vec<usize> = (0..times.len()).collect();
    order.sort_by(|a, b| times[*b].total.cmp(&times[*a].total));
    out.push_str("M2 TIMING slowest 20 cases (total_s kind case: phases):\n");
    for i in order.into_iter().take(20) {
        let t = &times[i];
        let phases: Vec<String> = PHASES
            .iter()
            .filter(|p| !t.phase(p).is_zero())
            .map(|p| format!("{p} {}", secs(t.phase(p))))
            .chain([format!("harness {}", secs(t.harness()))])
            .collect();
        out.push_str(&format!(
            "  {:>7} {:<6} {}: {}\n",
            secs(t.total),
            kind(&results[i].0),
            results[i].0.id,
            phases.join(", ")
        ));
    }
    out
}

/// `M2_RECORD_PREFIX` (the gate puts it next to its run log), else `m2-run` in the target
/// profile dir (`target/debug/m2-run`).
fn record_prefix() -> PathBuf {
    match std::env::var_os("M2_RECORD_PREFIX") {
        Some(p) => PathBuf::from(p),
        None => {
            let exe = std::env::current_exe().expect("current exe");
            exe.parent()
                .and_then(Path::parent)
                .map(|d| d.join("m2-run"))
                .expect("target dir")
        }
    }
}

/// Writes `<prefix>-timings.tsv` (per case: kind, start and end offsets from the start of the
/// run, total and per-phase seconds, `-` for a side
/// that did not run), `<prefix>-verdicts.txt` (per case, in case order: [`verdict`]) and
/// `<prefix>-details.txt` (every non-passing case's failure lines). Returns the paths.
fn write_records(
    prefix: &Path,
    results: &[(harness::Case, Outcome)],
    times: &[CaseTime],
) -> std::io::Result<Vec<String>> {
    let path = |suffix: &str| {
        let mut p = prefix.as_os_str().to_owned();
        p.push(suffix);
        PathBuf::from(p)
    };
    let mut tsv = format!(
        "case\tkind\tstart_s\tend_s\ttotal_s\t{}\tharness_s\n",
        PHASES
            .iter()
            .map(|p| format!("{p}_s"))
            .collect::<Vec<_>>()
            .join("\t")
    );
    let mut verdicts = String::new();
    let mut details = String::new();
    for ((c, o), t) in results.iter().zip(times) {
        let phases: Vec<String> = PHASES
            .iter()
            .map(|p| match t.phases.get(p) {
                Some(d) => format!("{:.3}", d.as_secs_f64()),
                None => "-".into(),
            })
            .collect();
        tsv.push_str(&format!(
            "{}\t{}\t{:.3}\t{:.3}\t{:.3}\t{}\t{:.3}\n",
            c.id,
            kind(c),
            t.start.as_secs_f64(),
            (t.start + t.total).as_secs_f64(),
            t.total.as_secs_f64(),
            phases.join("\t"),
            t.harness().as_secs_f64()
        ));
        verdicts.push_str(&verdict(c, o));
        verdicts.push('\n');
        match o {
            Outcome::Pass => {}
            Outcome::Fail(d) => {
                details.push_str(&format!("== {} FAIL\n", c.id));
                for l in d {
                    details.push_str(l);
                    details.push('\n');
                }
            }
            Outcome::Skip(why) => details.push_str(&format!("== {} SKIP\n{why}\n", c.id)),
        }
    }
    let mut out = Vec::new();
    for (suffix, text) in [
        ("-timings.tsv", tsv),
        ("-verdicts.txt", verdicts),
        ("-details.txt", details),
    ] {
        let p = path(suffix);
        std::fs::write(&p, text)?;
        out.push(p.display().to_string());
    }
    Ok(out)
}

/// `show-rs <filter>` prints sam-rs's own normalized result for each case and writes
/// nothing: the reviewed source of a divergence case's `sam_rs_expect` pin. Docker cases only
/// with `--docker` (outside the netns; the harness isolates credentials in-process).
fn show_rs(cases: &[harness::Case], docker: bool, finch: bool) {
    let (bin, header) = bin();
    if let Some(h) = &header {
        print!("{h}");
    }
    for c in cases
        .iter()
        .filter(|c| (docker || !c.docker()) && (finch || !c.finch()))
    {
        match harness::run_case(c, &Side::Rust { bin: bin.clone() }) {
            Ok(v) => println!(
                "{}\n{}",
                c.id,
                serde_json::to_string_pretty(&v).expect("json")
            ),
            Err(e) => println!("ERROR {}: {e}", c.id),
        }
    }
}

/// `show-py <filter>` (netns oracle, `M2_ORACLE_MODE=show-py oracle.sh <filter>`) prints
/// Python sam's normalized result for each non-Docker case, stderr included even under
/// `ignore_stderr`, and writes nothing: a trace run never overwrites an expected.json.
fn show_py(cases: &[harness::Case]) {
    let upstream = std::env::var_os("SAM_UPSTREAM_DIR")
        .map(PathBuf::from)
        .expect("SAM_UPSTREAM_DIR (the directory holding the aws-sam-cli checkout) must be set");
    for c in cases.iter().filter(|c| !c.container()) {
        let mut c = c.clone();
        c.spec["ignore_stderr"] = serde_json::Value::Bool(false);
        match harness::run_case(
            &c,
            &Side::Python {
                upstream: upstream.clone(),
            },
        ) {
            Ok(v) => println!(
                "{}\n{}",
                c.id,
                serde_json::to_string_pretty(&v).expect("json")
            ),
            Err(e) => println!("ERROR {}: {e}", c.id),
        }
    }
}

/// `record` (netns oracle, `oracle.sh`) records every case except the Docker ones; `record
/// --docker` (`oracle_docker.sh`, outside the netns, so Python sam can reach the Docker
/// daemon) records only the Docker cases; Python sam's AWS calls go to the fake (see
/// harness.rs). A netns run never drives Docker from Python sam.
fn record(cases: &[harness::Case], docker: bool, finch: bool) {
    let upstream = std::env::var_os("SAM_UPSTREAM_DIR")
        .map(PathBuf::from)
        .expect("SAM_UPSTREAM_DIR (the directory holding the aws-sam-cli checkout) must be set");
    if (docker || finch) && std::env::var_os("M2_DOCKER_ORACLE").is_none() {
        eprintln!("record --docker / --finch runs only through tests/m2/oracle_docker.sh");
        std::process::exit(2);
    }
    for c in cases {
        let hand = c.spec["note"]
            .as_str()
            .is_some_and(|n| n.starts_with("Hand-recorded"));
        // `--docker` records the Docker cases, `--finch` the Finch cases, neither the rest.
        let wanted = if c.finch() {
            finch
        } else if c.docker() {
            docker
        } else {
            !docker && !finch
        };
        if !wanted || hand {
            if hand {
                println!(
                    "SKIP {} (expected.json is hand-recorded, see its case.json note)",
                    c.id
                );
            } else if c.finch() {
                println!("SKIP {} (Finch case: oracle_docker.sh --finch)", c.id);
            } else if c.docker() {
                println!("SKIP {} (Docker case: recorded by oracle_docker.sh)", c.id);
            }
            continue;
        }
        match harness::run_case(
            c,
            &Side::Python {
                upstream: upstream.clone(),
            },
        ) {
            Ok(v) => {
                let text = serde_json::to_string_pretty(&v).expect("json") + "\n";
                std::fs::write(c.expected_path(), text).expect("write expected.json");
                println!("recorded {} (exit {})", c.id, v["exit_code"]);
            }
            Err(e) => println!("ERROR {}: {e}", c.id),
        }
    }
}
