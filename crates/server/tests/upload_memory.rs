//! D219: what a worker's upload costs while it is parsed, checked against real allocations, whatever a
//! leaked token sends. Its own binary, so the counting allocator does not touch other tests.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use magnetar_server::fleet::MAX_RESULTS;
use magnetar_server::fleet::proto::{DhtOutcome, SentResults};

struct Counting;

thread_local! {
    static LIVE: Cell<isize> = const { Cell::new(0) };
    static PEAK: Cell<isize> = const { Cell::new(0) };
}

/// The chunk glibc's malloc takes for `n` bytes: `n` + an 8 B header, rounded to 16, at least 32.
fn chunk(n: usize) -> isize {
    (n.saturating_add(8 + 15) & !15).max(32) as isize
}

fn add(n: isize) {
    // `try_with`: the thread-locals may already be gone while a thread exits.
    let _ = LIVE.try_with(|l| {
        let v = l.get() + n;
        l.set(v);
        let _ = PEAK.try_with(|p| p.set(p.get().max(v)));
    });
}

// SAFETY: forwards every call to `System` unchanged; the counters are plain thread-locals.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        add(chunk(l.size()));
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        add(-chunk(l.size()));
        unsafe { System.dealloc(p, l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        add(chunk(new) - chunk(l.size()));
        unsafe { System.realloc(p, l, new) }
    }
}

#[global_allocator]
static A: Counting = Counting;

/// Run `f`, returning its result and its peak above the starting point.
fn measure<T>(f: impl FnOnce() -> T) -> (T, usize) {
    let start = LIVE.with(Cell::get);
    PEAK.with(|p| p.set(start));
    let out = f();
    (out, (PEAK.with(Cell::get) - start) as usize)
}

const MIB: usize = 1 << 20;

/// `head`, then `unit` until about 4 MiB, then `tail`.
fn body(head: &str, unit: &str, tail: &str) -> String {
    let n = 4 * MIB / unit.len();
    format!("{head}{}{tail}", unit.repeat(n))
}

/// The strings and the JSON of the probes are copies of the body. Nothing may cost more than that.
#[test]
fn a_parsed_upload_is_not_larger_than_its_body() {
    const ITEM: &str = r#"{"sighted":"a","kind":"private""#;
    let bodies = [
        (
            "empty probe files",
            body(
                &format!(r#"{{"items":[{ITEM},"probe":{{"files":["#),
                "{},",
                "{}]}}]}",
            ),
        ),
        (
            "empty tracks",
            body(
                &format!(r#"{{"items":[{ITEM},"probe":{{"files":[{{"video":{{"audio":["#),
                "{},",
                "{}]}}]}}]}",
            ),
        ),
        (
            "a field nobody knows",
            body(&format!(r#"{{"items":[{ITEM},"x":["#), "0,", "0]}]}"),
        ),
        (
            "too many items",
            body(
                r#"{"items":["#,
                &format!("{ITEM}}},"),
                &format!("{ITEM}}}]}}"),
            ),
        ),
        (
            "one dict",
            body(
                r#"{"items":[{"sighted":"a","kind":"metadata","raw":""#,
                "ZGR0",
                r#""}]}"#,
            ),
        ),
    ];
    for (what, body) in bodies {
        let (read, peak) = measure(|| serde_json::from_slice::<SentResults>(body.as_bytes()));
        let items = read.unwrap().items;
        assert!(!items.is_empty(), "{what}");
        // Growing a string copies it: up to three times its length for a moment.
        assert!(peak <= 3 * body.len() + MIB, "{what}: {peak} bytes");
    }
}

/// One past the limit is kept, so that the upload is refused, and not taken without its end.
#[test]
fn an_upload_with_too_many_items_is_seen_as_one() {
    let item = r#"{"sighted":"a","kind":"v2_only"}"#;
    for (sent, kept) in [
        (MAX_RESULTS, MAX_RESULTS),
        (MAX_RESULTS + 1, MAX_RESULTS + 1),
        (3 * MAX_RESULTS, MAX_RESULTS + 1),
    ] {
        let body = format!(r#"{{"items":[{}]}}"#, vec![item; sent].join(","));
        let read: SentResults = serde_json::from_str(&body).unwrap();
        assert_eq!(read.items.len(), kept);
        assert_eq!(read.items[0].outcome, DhtOutcome::V2Only);
    }
    assert!(serde_json::from_str::<SentResults>(r#"{"items":[1]}"#).is_err());
}
