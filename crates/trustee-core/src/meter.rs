//! THE HONEST-METER LINE (nghr e80b03ac — the per-session bound record's FIRST deliverable;
//! the CPO's ADD613: "instrument first").
//!
//! One INFO line per live-session removal (the destroy route, or the per-user cap's eviction)
//! carrying the numbers systemd's "memory peak" cannot: the PROCESS's anonymous RSS (never the
//! cgroup's page cache), how many sessions stay live (the covariate), and the removed session's
//! context size (the proxy for its share). A per-session memory number does not exist in this
//! engine — a session is an in-process tokio task (session.rs; no rlimit/cgroup bounds it) — so
//! this line is the SERIES from which the engine-level bound's number will be read (the per-session
//! p50/p99 over ≥1 week with concurrency as the covariate; the bound ≥3× the p99; DEFAULT OFF;
//! the number in config, never a literal; the re-open bar: a healthy session ever shed = the
//! number was wrong). The meter is READ-ONLY (one file read + a registry count) and always on:
//! a healthy engine costs one line per destroy.
//!
//! A SHED MUST BE LEGIBLE AFTER THE FACT FROM THE SESSION's OWN RECORD (the CPO's line): the
//! bound's build, when it comes, writes its fate beside these same fields on the session's last line.
//!
//! ADD614 (the CPO's reading of the fields, 2026-12-30): the line also names THE BAR THE NUMBER IS
//! MEASURED AGAINST — `bound_kb=<the bound in force|na>` — because a ledger line that says "anon
//! 352444 tripped" without the bound it tripped is reconstructed, not read: the bound lives in config
//! and config moves. `na` when no bound is in force (never a zero); the token `memory_shed` is the
//! reason the bound's build will write, in the enum from the day the field exists.

/// Parse `RssAnon:` (in kB) out of a `/proc/<pid>/status` text.
///
/// Pure — the pin's fixture is a verbatim status excerpt. The key is matched as a whole line
/// (`RssAnon:` at line start), so `VmRSS`/`RssFile`/`RssShmem` never match by prefix.
pub fn parse_rss_anon_kb(status_text: &str) -> Option<u64> {
    status_text.lines().find_map(|line| {
        let rest = line.strip_prefix("RssAnon:")?;
        rest.trim().strip_suffix("kB")?.trim().parse::<u64>().ok()
    })
}

/// This process's own anonymous RSS in kB (Linux `/proc/self/status`); `None` elsewhere or
/// unreadable — the line then carries `anon_rss_kb=na` rather than a zero that would read as
/// "no memory" (an error converted into a value that looks like an answer is the lying-absence class).
pub fn proc_rss_anon_kb() -> Option<u64> {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|t| parse_rss_anon_kb(&t))
}

/// The honest-meter line, as one string (pure; the pins read it verbatim).
///
/// `sessions_live`/`users_live` are counted AFTER the removal — the covariate at the destroy instant.
/// `bound_kb` is the engine-level bound IN FORCE at that instant (ADD614) — `None` renders `na`.
#[allow(clippy::too_many_arguments)]
pub fn session_meter_line(
    session_id: &str,
    reason: &str,
    anon_rss_kb: Option<u64>,
    bound_kb: Option<u64>,
    sessions_live: usize,
    users_live: usize,
    ctx_tokens: usize,
    handoffs: u32,
) -> String {
    let anon = match anon_rss_kb {
        Some(kb) => kb.to_string(),
        None => "na".to_string(),
    };
    let bound = match bound_kb {
        Some(kb) => kb.to_string(),
        None => "na".to_string(),
    };
    format!(
        "session meter: session={session_id} reason={reason} anon_rss_kb={anon} bound_kb={bound} \
         sessions_live={sessions_live} users_live={users_live} ctx_tokens={ctx_tokens} \
         handoffs={handoffs}"
    )
}

/// The wire labels for the removal sites: the two that exist (`destroy`, the per-user cap's
/// `evict_cap`) and the one the bound's build will write (ADD613 (b) / ADD614: a shed that logged
/// itself as a destroy would be a lying fate, one field over).
pub const REASON_DESTROY: &str = "destroy";
pub const REASON_EVICT_CAP: &str = "evict_cap";
pub const REASON_MEMORY_SHED: &str = "memory_shed";

#[cfg(test)]
mod tests {
    use super::*;

    const STATUS_FIXTURE: &str = "Name:\ttrustee\nUmask:\t0022\nState:\tR (running)\nTgid:\t3321260\nNgid:\t0\nPid:\t3321260\nPPid:\t1\nTracerPid:\t0\nUid:\t1000\t1000\t1000\t1000\nGid:\t1000\t1000\t1000\t1000\nFDSize:\t256\nGroups:\t1000 \nNStgid:\t3321260\nNSpid:\t3321260\nNSpgid:\t3321260\nNSsid:\t1\nVmPeak:\t\t 998908 kB\nVmSize:\t\t 998908 kB\nVmLck:\t\t      0 kB\nVmPin:\t\t      0 kB\nVmHWM:\t\t 386368 kB\nVmRSS:\t\t 374940 kB\nRssAnon:\t\t 352444 kB\nRssFile:\t\t  22496 kB\nRssShmem:\t\t      0 kB\nVmData:\t\t 216280 kB\nVmStk:\t\t    132 kB\nVmExe:\t\t   9588 kB\nVmLib:\t\t   3820 kB\nVmPTE:\t\t    1084 kB\nVmSwap:\t\t   1392 kB\nHugetlbPages:\t      0 kB\nCoreDumping:\t0\nTHP_enabled:\t0\nThreads:\t26\n";

    #[test]
    fn meter_reads_rss_anon_from_a_verbatim_status_not_its_prefix_siblings() {
        // The W366 specimen (nox pid 3321260 at 22:28Z): RssAnon 352,444 kB while VmRSS reads
        // 374,940 and RssFile 22,496 — the anonymous share is the honest number.
        assert_eq!(parse_rss_anon_kb(STATUS_FIXTURE), Some(352_444));
    }

    #[test]
    fn meter_reads_none_when_the_key_is_absent_never_zero() {
        assert_eq!(parse_rss_anon_kb("Name:\ttrustee\nVmRSS:\t 100 kB\n"), None);
        assert_eq!(parse_rss_anon_kb(""), None);
        // A malformed value is None, not a parsed prefix.
        assert_eq!(parse_rss_anon_kb("RssAnon:\t abc kB\n"), None);
    }

    #[test]
    fn the_line_carries_every_field_and_na_for_an_unreadable_meter() {
        let line = session_meter_line("session_2026_12_29_22_25_416ab3dc", REASON_DESTROY, Some(352_444), None, 0, 0, 12_345, 2);
        assert_eq!(
            line,
            "session meter: session=session_2026_12_29_22_25_416ab3dc reason=destroy anon_rss_kb=352444 bound_kb=na sessions_live=0 users_live=0 ctx_tokens=12345 handoffs=2"
        );
        let evict = session_meter_line("s", REASON_EVICT_CAP, None, None, 3, 1, 0, 0);
        assert_eq!(
            evict,
            "session meter: session=s reason=evict_cap anon_rss_kb=na bound_kb=na sessions_live=3 users_live=1 ctx_tokens=0 handoffs=0"
        );
    }

    /// ★ ADD614: the bar the number is measured against is ON the line — the bound in force renders
    /// as its kB, and no bound in force renders `na` (never a zero: a zero bar would read as "trips
    /// on everything"). The shed's own reason token is in the enum from the day the field exists.
    #[test]
    fn the_line_names_the_bound_in_force_and_never_a_zero_bar() {
        let line = session_meter_line("s", REASON_MEMORY_SHED, Some(1_048_576), Some(1_048_576), 7, 3, 42, 1);
        assert_eq!(
            line,
            "session meter: session=s reason=memory_shed anon_rss_kb=1048576 bound_kb=1048576 sessions_live=7 users_live=3 ctx_tokens=42 handoffs=1"
        );
        assert!(line.contains(" bound_kb=1048576 sessions_live="), "the bar sits beside its number — got: {line}");
        assert!(session_meter_line("s", REASON_DESTROY, Some(1), Some(0), 0, 0, 0, 0).contains(" bound_kb=0 "), "a configured zero is a number, rendered as written");
        assert_eq!(REASON_MEMORY_SHED, "memory_shed");
    }

    #[test]
    fn the_live_meter_reads_this_test_process() {
        // On Linux the test process has a status file; elsewhere the meter answers None honestly.
        let v = proc_rss_anon_kb();
        if cfg!(target_os = "linux") {
            assert!(v.is_some_and(|kb| kb > 0), "a running linux process has anonymous rss");
        } else {
            assert!(v.is_none());
        }
    }
}
