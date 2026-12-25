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

/// Finds the device saved as `wanted`, a label from [`unique_labels`]. If one of two identical
/// devices was removed, the other is renamed from "A (2)" to "A": it is taken when it is the
/// only one left with that name.
pub fn find_device<T>(devices: Vec<(String, T)>, wanted: &str) -> Option<T> {
    if !devices.iter().any(|d| d.0 == wanted) {
        let name = base_name(wanted)?;
        let mut same = devices.into_iter().filter(|d| base_name(&d.0).unwrap_or(&d.0) == name);
        return match (same.next(), same.next()) {
            (Some(only), None) => Some(only.1),
            _ => None,
        };
    }
    devices.into_iter().find(|d| d.0 == wanted).map(|d| d.1)
}

/// "A" for "A (2)", the label of a device that has a namesake.
fn base_name(label: &str) -> Option<&str> {
    let (name, n) = label.strip_suffix(')')?.rsplit_once(" (")?;
    (!n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).then_some(name)
}

#[cfg(test)]
mod tests {
    use super::find_device;

    fn list(labels: &[&'static str]) -> Vec<(String, &'static str)> {
        labels.iter().map(|l| (l.to_string(), *l)).collect()
    }

    #[test]
    fn saved_devices_are_found_by_label() {
        assert_eq!(find_device(list(&["A", "B", "A (2)"]), "A (2)"), Some("A (2)"));
        assert_eq!(find_device(list(&["A", "B"]), "B"), Some("B"));
        assert_eq!(find_device(list(&["A", "B"]), "C"), None);
    }

    #[test]
    fn the_second_of_two_identical_devices_is_found_once_alone() {
        assert_eq!(find_device(list(&["B", "A"]), "A (2)"), Some("A"));
        // Still two others: which one was meant is unknown.
        assert_eq!(find_device(list(&["A", "A (2)"]), "A (3)"), None);
        // Parentheses of the name itself are not a number.
        assert_eq!(find_device(list(&["Speakers"]), "Speakers (Realtek(R) Audio)"), None);
    }

    #[test]
    fn identical_devices_stay_distinguishable() {
        let names = ["A", "B", "A", "A"].map(String::from);
        assert_eq!(super::unique_labels(names), ["A", "B", "A (2)", "A (3)"]);
    }
}
