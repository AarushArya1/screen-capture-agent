//! Collector probe for real machines: polls the platform sources quickly and
//! reports only counts and memory, never titles or app names.
//!
//!     cargo run --release --example probe -- [polls]

use orcapo_agent::collectors::idle::SystemIdleSource;
use orcapo_agent::collectors::window::SystemWindowSource;
use orcapo_agent::collectors::{IdleSource, WindowSource};

fn rss_kb() -> String {
    std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &std::process::id().to_string()])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|_| "?".into())
}

fn main() {
    let polls: u64 = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(20_000);
    let mut win = SystemWindowSource;
    let mut idle = SystemIdleSource;
    println!("titles_permitted: {:?}", win.titles_permitted());
    let (mut some, mut titled, mut idle_ok) = (0u64, 0u64, 0u64);
    let mut apps = std::collections::HashSet::new();
    let start = std::time::Instant::now();
    for i in 1..=polls {
        if let Some(w) = win.active_window() {
            some += 1;
            titled += u64::from(!w.title.is_empty());
            apps.insert(w.app);
        }
        idle_ok += u64::from(idle.idle_seconds().is_ok());
        if i % (polls / 5).max(1) == 0 {
            println!("poll {i:>6}: rss_kb={}", rss_kb());
        }
    }
    let per_poll = start.elapsed().as_secs_f64() * 1000.0 / polls as f64;
    println!(
        "polls={polls} window={some} with_title={titled} idle_ok={idle_ok} distinct_apps={} ms_per_poll={per_poll:.3}",
        apps.len()
    );
}
