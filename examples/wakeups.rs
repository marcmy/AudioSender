//! How late this computer wakes a thread that sleeps or waits for a packet, at normal and at
//! raised priority. Real-time audio depends on it: `cargo run --release --example wakeups`

use audio_sender::platform::thread::raise_priority;
use std::net::UdpSocket;
use std::thread;
use std::time::{Duration, Instant};

const ROUNDS: usize = 1000;
const PERIOD: Duration = Duration::from_millis(5);

fn report(what: &str, raised: bool, mut late: Vec<f64>) {
    late.sort_by(f64::total_cmp);
    let at = |share: f64| late[((late.len() - 1) as f64 * share) as usize];
    let priority = if raised { "raised" } else { "normal" };
    let (median, p99, max) = (at(0.5), at(0.99), at(1.0));
    println!("| {what} | {priority} | {median:.2} ms | {p99:.2} ms | {max:.2} ms |");
}

fn sleeping(raised: bool) -> Vec<f64> {
    let _priority = raised.then(raise_priority);
    let mut next = Instant::now();
    (0..ROUNDS)
        .map(|_| {
            next += PERIOD;
            thread::sleep(next.saturating_duration_since(Instant::now()));
            next.elapsed().as_secs_f64() * 1000.0
        })
        .collect()
}

fn receiving(raised: bool) -> Vec<f64> {
    let _priority = raised.then(raise_priority);
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    socket.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
    let to = socket.local_addr().unwrap();
    let start = Instant::now();
    thread::spawn(move || {
        let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
        for _ in 0..ROUNDS {
            thread::sleep(PERIOD);
            let sent = start.elapsed().as_nanos() as u64;
            let _ = sender.send_to(&sent.to_le_bytes(), to);
        }
    });
    let mut buf = [0u8; 8];
    (0..ROUNDS)
        .map_while(|_| {
            socket.recv(&mut buf).ok()?;
            Some((start.elapsed().as_nanos() as u64 - u64::from_le_bytes(buf)) as f64 / 1e6)
        })
        .collect()
}

fn main() {
    println!("| Waiting for | Priority | Median | 99 % | Worst |\n|---|---|---|---|---|");
    for raised in [false, true] {
        let late = thread::spawn(move || sleeping(raised)).join().unwrap();
        report("a timer", raised, late);
        let late = thread::spawn(move || receiving(raised)).join().unwrap();
        report("a packet", raised, late);
    }
}
