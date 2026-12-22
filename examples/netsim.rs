//! Prints how the receive buffer behaves under simulated network conditions:
//! `cargo run --release --example netsim`
#[path = "../tests/common/mod.rs"]
mod common;
use common::*;

fn main() {
    println!("5 simulated minutes each, 5 ms packets, sender clock 50 ppm fast.");
    println!(
        "Latency: capture handover to output handover. Interruptions exclude the first 10 s.\n"
    );
    println!(
        "| Network | Device period | Safety | Latency | Interruptions per minute | Worst buffer |"
    );
    println!("|---|---|---|---|---|---|");
    for net in [IDEAL, WIRED, WIFI_GOOD, WIFI_BUSY, STALLS] {
        for (callback_frames, safety_ms) in [(128, 2.0), (128, 5.0), (480, 2.0), (480, 5.0)] {
            let r = Sim {
                net,
                callback_frames,
                safety_ms,
                seconds: 300.0,
                drift_ppm: 50.0,
                ..Default::default()
            }
            .run();
            // Seconds counted: the simulation records whole seconds only.
            let counted = r.seconds.len().clamp(10, 300) - 10;
            println!(
                "| {} | {:.1} ms | {safety_ms} ms | {:.1} ms | {:.1} | {:.0} ms |",
                net.name,
                callback_frames as f32 / 48.0,
                r.latency(60, 300),
                r.underruns(10, 300) as f32 / counted.max(1) as f32 * 60.0,
                r.max_buffered_ms,
            );
        }
    }
}
