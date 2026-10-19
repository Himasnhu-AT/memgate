//! Test helper: allocates and touches MB mebibytes, then sleeps.
//!
//!     alloc MB [SECS]
//!
//! Used by memgate's integration tests to grow a process past an RSS cap.

use std::time::Duration;

fn main() {
    let mut args = std::env::args().skip(1);
    let mb: usize = args.next().and_then(|a| a.parse().ok()).unwrap_or(64);
    let secs: f64 = args.next().and_then(|a| a.parse().ok()).unwrap_or(30.0);
    let mut blocks = Vec::with_capacity(mb);
    for _ in 0..mb {
        let mut block = vec![0u8; 1 << 20];
        for i in (0..block.len()).step_by(4096) {
            block[i] = 1;
        }
        blocks.push(block);
        std::thread::sleep(Duration::from_millis(2));
    }
    std::hint::black_box(&blocks);
    std::thread::sleep(Duration::from_secs_f64(secs));
}
