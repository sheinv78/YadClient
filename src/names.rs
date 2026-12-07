use crate::provider::Resource;
use std::collections::HashMap;

// Допустимые в NTFS имена остаются читаемыми. Совпадения разрешаются в пределах каталога.
fn local_name(name: &str) -> String {
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end_matches(' ')
        .to_uppercase();
    let device = matches!(
        stem.as_str(),
        "CON" | "NUL" | "PRN" | "AUX" | "CONIN$" | "CONOUT$"
    ) || ["COM", "LPT"].iter().any(|prefix| {
        stem.strip_prefix(prefix).is_some_and(|s| {
            matches!(
                s,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    });
    let tail = name.trim_end_matches(['.', ' ']).len();
    let mut encoded = String::new();
    for (index, ch) in name.char_indices() {
        if ch.is_ascii_control()
            || "<>:\"/\\|?*".contains(ch)
            || index >= tail
            || (index == 0 && device)
        {
            for byte in ch.encode_utf8(&mut [0u8; 4]).bytes() {
                use std::fmt::Write;
                let _ = write!(encoded, "%{byte:02X}");
            }
        } else {
            encoded.push(ch);
        }
    }
    encoded
}

pub fn unique_name(name: &str, suffix: &str) -> String {
    let mut stem = name.to_owned();
    if stem.encode_utf16().count() + suffix.len() <= 255 {
        stem.push_str(suffix);
        return stem;
    }
    // Стабильное окончание позволяет повторно найти длинное имя после перезапуска.
    let hash = name.bytes().fold(0xcbf29ce484222325u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
    });
    let ending = format!("~{hash:016x}{suffix}");
    while stem.encode_utf16().count() + ending.len() > 255 {
        stem.pop();
    }
    stem.push_str(&ending);
    stem
}

pub fn named_resources(resources: Vec<Resource>) -> (Vec<(String, Resource)>, bool) {
    let count = resources.len();
    let mut groups = HashMap::<String, Vec<(String, Resource)>>::new();
    for resource in resources {
        let name = local_name(&resource.name);
        groups
            .entry(name.to_uppercase())
            .or_default()
            .push((name, resource));
    }
    let has_collisions = groups.len() != count;
    let mut entries = Vec::with_capacity(count);
    for (_, mut group) in groups {
        group.sort_by(|a, b| a.0.cmp(&b.0));
        for (index, (name, resource)) in group.into_iter().enumerate() {
            let suffix = if index == 0 {
                String::new()
            } else {
                format!("~{index}")
            };
            entries.push((unique_name(&name, &suffix), resource));
        }
    }
    (entries, has_collisions)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_windows_device_names_and_separators_to_single_components() {
        for (input, expected) in [
            ("CON.txt", "%43ON.txt"),
            ("com¹", "%63om¹"),
            ("a\\b", "a%5Cb"),
            ("name. ", "name%2E%20"),
            ("100%", "100%"),
            ("Ёж 🦔.txt", "Ёж 🦔.txt"),
        ] {
            assert_eq!(local_name(input), expected);
        }
        assert_eq!(local_name(".."), "%2E%2E");
        assert!(unique_name(&"🦔".repeat(150), "~1").encode_utf16().count() <= 255);
    }
}
