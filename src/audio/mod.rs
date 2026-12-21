pub mod capture;
pub mod codec;
pub mod decoder;
pub mod input;
pub mod output;
pub mod packetizer;
pub mod player;
pub mod playout;
pub mod reorder;
pub mod resampler;
pub mod types;

/// Makes device names unique, so that one of two identical headsets can be picked by name.
pub fn unique_labels(names: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut labels: Vec<String> = vec![];
    for name in names {
        let mut label = name.clone();
        let mut n = 2;
        while labels.contains(&label) {
            label = format!("{name} ({n})");
            n += 1;
        }
        labels.push(label);
    }
    labels
}

#[cfg(test)]
mod tests {
    #[test]
    fn identical_devices_stay_distinguishable() {
        let names = ["A", "B", "A", "A"].map(String::from);
        assert_eq!(super::unique_labels(names), ["A", "B", "A (2)", "A (3)"]);
    }
}
