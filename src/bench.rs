//! `nakedbox bench`: how many boxes this computer really runs at the same time.
//!
//! It starts boxes a few at a time and keeps all of them running. After each
//! wave it checks that every box still answers, how fast, how much of your
//! memory they really take and how much CPU they burn while idle. It stops at
//! the first limit it meets (or at --max), prints what it saw, and puts every
//! box away again. Nothing is estimated that was not measured, except the
//! last line, which says so.

use crate::fleet::{self, mb_text};
use crate::vm::{self, BoxVm, Opts};
use serde_json::{json, Value};
use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const JOB: &str = "i=0; while [ $i -lt 20000 ]; do i=$((i+1)); done; echo ok";

struct Held {
    vm: Arc<BoxVm>,
    stop: mpsc::Sender<()>,
}

/// Start n boxes at once. Each lives in its own thread until the bench is over.
fn boot_wave(o: &Opts, n: usize, threads: &mut Vec<JoinHandle<()>>) -> Vec<Result<(Held, f64), String>> {
    let (tx, rx) = mpsc::channel();
    for _ in 0..n {
        let o = o.clone();
        let tx = tx.clone();
        threads.push(std::thread::spawn(move || {
            let t = Instant::now();
            match BoxVm::boot(&o) {
                Ok(vm) => {
                    let vm = Arc::new(vm);
                    let (stx, srx) = mpsc::channel::<()>();
                    let _ = tx.send(Ok((Held { vm: vm.clone(), stop: stx }, t.elapsed().as_secs_f64() * 1000.0)));
                    let _ = srx.recv();
                    vm.stop();
                }
                Err(e) => {
                    let _ = tx.send(Err(e));
                }
            }
        }));
    }
    drop(tx);
    rx.iter().take(n).collect()
}

fn step(vm: &BoxVm, cmd: &str) -> Result<f64, String> {
    let t = Instant::now();
    let v = vm.call(json!({"op":"run","cmd":cmd,"timeout":300}), Duration::from_secs(330))?;
    if v["code"] != json!(0) {
        return Err(format!("the command failed in the box: {}", v["stderr"].as_str().unwrap_or("").trim()));
    }
    Ok(t.elapsed().as_secs_f64() * 1000.0)
}

fn all_at_once(boxes: &[Held], cmd: &str) -> Vec<Result<f64, String>> {
    std::thread::scope(|s| {
        let hs: Vec<_> = boxes.iter().map(|b| s.spawn(move || step(&b.vm, cmd))).collect();
        hs.into_iter().map(|h| h.join().unwrap_or_else(|_| Err("crashed".into()))).collect()
    })
}

fn median(v: &mut [f64]) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

fn secs(ms: f64) -> String {
    if ms < 1000.0 {
        format!("{ms:.0} ms")
    } else {
        format!("{:.1} s", ms / 1000.0)
    }
}

/// CPU the boxes burn while doing nothing, in % of one CPU per box.
fn idle_cpu(boxes: &[Held]) -> f64 {
    let pids: Vec<u32> = boxes.iter().map(|b| b.vm.qemu_pid).collect();
    let a: f64 = pids.iter().filter_map(|p| fleet::proc_cpu_seconds(*p)).sum();
    let t = Instant::now();
    std::thread::sleep(Duration::from_secs(3));
    let b: f64 = pids.iter().filter_map(|p| fleet::proc_cpu_seconds(*p)).sum();
    (b - a) / t.elapsed().as_secs_f64() * 100.0 / pids.len().max(1) as f64
}

pub fn run(o: &Opts, max: u32, as_json: bool) -> i32 {
    let say = |s: String| {
        if !as_json {
            println!("{s}");
        }
    };
    let cpus = vm::host_cpus();
    let (total, avail0) = fleet::host_mem_mb();
    let (_, accel) = vm::accel();
    let reserve = (total * 0.10).clamp(1024.0, 4096.0);
    let wave = (cpus as usize).clamp(2, 8);
    let speed = match accel {
        "kvm" | "hvf" => "hardware speedup",
        _ => "no hardware speedup (emulated CPU)",
    };
    say(format!("nakedbox bench · this computer: {cpus} CPUs, {} memory ({} free), {speed}", mb_text(total), mb_text(avail0)));
    say(format!(
        "box size: {} · up to {max} boxes, {wave} at a time, keeping {} of memory free for you\n",
        fleet::sizes_text(o.cpus, o.mem, o.disk_mb),
        mb_text(reserve)
    ));
    if let Err(e) = vm::find_qemu(o) {
        eprintln!("{e}");
        return 1;
    }
    let mut threads = vec![];
    let mut boxes: Vec<Held> = vec![];
    let mut rows: Vec<Value> = vec![];
    let mut boot_ms: Vec<f64> = vec![];
    let stop_why;

    // 1. one box alone: the baseline
    match boot_wave(o, 1, &mut threads).pop() {
        Some(Ok((h, ms))) => {
            boot_ms.push(ms);
            boxes.push(h);
        }
        Some(Err(e)) => {
            eprintln!("nakedbox: the first box did not start: {e}");
            return 1;
        }
        None => return 1,
    }
    std::thread::sleep(Duration::from_millis(800));
    let _ = step(&boxes[0].vm, "true");
    let mut alone: Vec<f64> = (0..3).filter_map(|_| step(&boxes[0].vm, JOB).ok()).collect();
    let job_alone = median(&mut alone);
    let mut st1: Vec<f64> = (0..5).filter_map(|_| step(&boxes[0].vm, "echo ok").ok()).collect();
    let step_alone = median(&mut st1);
    say(format!("one box: started in {}, a step takes {}, a small CPU job {}", secs(boot_ms[0]), secs(step_alone), secs(job_alone)));
    say(format!("\n  {:>5}  {:>13}  {:>15}  {:>18}  {:>21}", "boxes", "memory taken", "idle CPU each", "one step (others", "all step at once"));
    say(format!("  {:>5}  {:>13}  {:>15}  {:>18}  {:>21}", "", "(all boxes)", "", "sit idle)", "(slowest of them)"));

    // 2. more and more boxes, all kept running
    loop {
        std::thread::sleep(Duration::from_millis(1500));
        let n = boxes.len();
        let (_, avail) = fleet::host_mem_mb();
        let taken = (avail0 - avail).max(0.0);
        let pss: f64 = boxes.iter().filter_map(|b| fleet::proc_mem_mb(b.vm.qemu_pid)).sum();
        let idle = idle_cpu(&boxes);
        let probe = &boxes[n / 2].vm;
        let mut one: Vec<f64> = (0..3).filter_map(|_| step(probe, "echo ok").ok()).collect();
        let one_ms = median(&mut one);
        let burst = all_at_once(&boxes, "echo ok");
        let failed = burst.iter().filter(|r| r.is_err()).count();
        let mut ok: Vec<f64> = burst.iter().filter_map(|r| r.as_ref().ok().copied()).collect();
        ok.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let slowest = ok.last().copied().unwrap_or(0.0);
        say(format!(
            "  {:>5}  {:>13}  {:>14.1}%  {:>18}  {:>21}",
            n,
            mb_text(taken.max(pss)),
            idle,
            secs(one_ms),
            if failed > 0 { format!("{failed} did not answer") } else { secs(slowest) }
        ));
        rows.push(json!({"boxes": n, "mem_taken_mb": taken.round(), "pss_mb": pss.round(), "idle_cpu_pct_each": (idle * 10.0).round() / 10.0,
            "one_step_ms": one_ms.round(), "all_at_once_slowest_ms": slowest.round(), "all_at_once_median_ms": median(&mut ok.clone()).round(), "failed": failed,
            "mem_free_mb": avail.round()}));
        if failed > 0 {
            stop_why = format!("{failed} of {n} boxes stopped answering");
            break;
        }
        if one_ms > 2000.0 {
            stop_why = format!("a single step took {} with {n} boxes running, too slow to be useful", secs(one_ms));
            break;
        }
        if n as u32 >= max {
            stop_why = format!("that is the --max ({max}); try nakedbox bench --max {} to push further", (max * 2).min(500));
            break;
        }
        let per = (taken.max(pss) / n as f64).max(24.0);
        let next = wave.min(max as usize - n);
        if avail - per * next as f64 * 1.3 < reserve {
            stop_why = format!("more boxes would leave less than {} of memory for you", mb_text(reserve));
            break;
        }
        let res = boot_wave(o, next, &mut threads);
        let mut bad = None;
        for r in res {
            match r {
                Ok((h, ms)) => {
                    boot_ms.push(ms);
                    boxes.push(h);
                }
                Err(e) => bad = Some(e),
            }
        }
        if let Some(e) = bad {
            stop_why = format!("a box did not start: {e}");
            std::thread::sleep(Duration::from_millis(1500));
            break;
        }
    }

    // 3. everybody busy at the same moment
    let n = boxes.len();
    let busy = all_at_once(&boxes, JOB);
    let mut done: Vec<f64> = busy.iter().filter_map(|r| r.as_ref().ok().copied()).collect();
    let busy_med = median(&mut done);
    let busy_max = done.last().copied().unwrap_or(0.0);
    let busy_failed = busy.iter().filter(|r| r.is_err()).count();
    let (_, avail_end) = fleet::host_mem_mb();
    let last = rows.last().cloned().unwrap_or(json!({}));
    let taken = last["mem_taken_mb"].as_f64().unwrap_or(0.0).max(last["pss_mb"].as_f64().unwrap_or(0.0));
    let per_box = taken / n.max(1) as f64;
    let room = ((avail0 - reserve) / per_box.max(1.0)).floor().max(0.0) as u64;
    let mut boots = boot_ms.clone();
    let boot_med = median(&mut boots);

    // 4. put everything away
    let started = Instant::now();
    for b in boxes.drain(..) {
        let _ = b.stop.send(());
    }
    for t in threads {
        let _ = t.join();
    }
    let cleanup_ms = started.elapsed().as_secs_f64() * 1000.0;

    let report = json!({
        "host": {"cpus": cpus, "mem_total_mb": total.round(), "mem_free_mb_before": avail0.round(), "accel": accel, "os": std::env::consts::OS, "arch": std::env::consts::ARCH},
        "box": {"cpus": o.cpus, "mem_mb": o.mem, "disk_mb": o.disk_mb, "net": o.net},
        "max_together": n,
        "stopped_because": stop_why,
        "per_box_mem_mb": (per_box * 10.0).round() / 10.0,
        "boot_ms_median": boot_med.round(),
        "step_alone_ms": step_alone.round(),
        "job_alone_ms": job_alone.round(),
        "job_all_at_once_median_ms": busy_med.round(),
        "job_all_at_once_slowest_ms": busy_max.round(),
        "job_all_at_once_failed": busy_failed,
        "rows": rows,
        "room_by_memory_estimate": room,
        "mem_free_mb_after": avail_end.round(),
        "cleanup_ms": cleanup_ms.round(),
    });
    if as_json {
        println!("{}", serde_json::to_string_pretty(&report).unwrap_or_default());
        return 0;
    }
    let last_row = rows.last().cloned().unwrap_or(json!({}));
    println!("\nResult: {n} boxes ran at the same time on this computer{}.", if busy_failed == 0 { ", every one of them answering" } else { "" });
    println!(
        "  · each box took about {} of your memory (its limit was {}: a box only takes what it uses)",
        mb_text(per_box),
        vm::fmt_mb(o.mem as u64)
    );
    println!("  · while idle, each box used {:.1}% of one CPU", last_row["idle_cpu_pct_each"].as_f64().unwrap_or(0.0));
    println!("  · boxes started in {} each (median)", secs(boot_med));
    println!(
        "  · with all {n} running, a step in one box took {} (alone: {})",
        secs(last_row["one_step_ms"].as_f64().unwrap_or(0.0)),
        secs(step_alone)
    );
    println!(
        "  · when all {n} took a step at the very same moment, the slowest answered in {}",
        secs(last_row["all_at_once_slowest_ms"].as_f64().unwrap_or(0.0))
    );
    println!(
        "  · a small CPU job took {} alone and {} (slowest {}) when all {n} ran it at once on {cpus} CPUs",
        secs(job_alone),
        secs(busy_med),
        secs(busy_max)
    );
    println!("Stopped at {n} because {stop_why}.");
    println!(
        "By memory alone, about {room} idle boxes like these would fit (an estimate from the numbers above; boxes doing heavy work need more)."
    );
    println!("All bench boxes are gone again.");
    0
}
