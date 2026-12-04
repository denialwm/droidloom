//! Android names the device after its host.
//!
//! The model comes from the device tree, as the host's own About page shows
//! it. The maker is the model's first word when the device tree's first
//! compatible names the same vendor, as in `oneplus,iceland` for "OnePlus Pad
//! 4"; Android reports it as manufacturer and brand. The device name is the host's pretty hostname, else its hostname;
//! Android's system server copies it into `Settings.Global.DEVICE_NAME`.
//!
//! The chassis decides which Android alarms may wake the host from suspend: all
//! of them on a phone or tablet, only alarm clocks on a computer.

use std::fs;

const DEVICE_TREE_MODEL: &str = "/sys/firmware/devicetree/base/model";
const DEVICE_TREE_COMPATIBLE: &str = "/sys/firmware/devicetree/base/compatible";
const DEVICE_TREE_CHASSIS: &str = "/sys/firmware/devicetree/base/chassis-type";
const DMI_CHASSIS: &str = "/sys/class/dmi/id/chassis_type";
const MACHINE_INFO: &str = "/etc/machine-info";
const HOSTNAME: &str = "/proc/sys/kernel/hostname";
const DEFAULT_MODEL: &str = "Droidloom";
/// Android's limit for a property value, without the terminating NUL.
const VALUE_BYTES: usize = 91;
const MODEL_PROPERTIES: [&str; 2] = ["ro.product.model", "ro.product.product.model"];
const MAKER_PROPERTIES: [&str; 4] = [
    "ro.product.manufacturer",
    "ro.product.product.manufacturer",
    "ro.product.brand",
    "ro.product.product.brand",
];
pub(crate) const DEVICE_NAME_PROPERTY: &str = "ro.droidloom.device_name";
const CHASSIS_PROPERTY: &str = "ro.droidloom.chassis";

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Identity {
    pub model: String,
    pub maker: Option<String>,
    pub name: Option<String>,
    /// As hostnamectl names it; only `handset` and `tablet` matter.
    pub chassis: Option<String>,
}

pub(crate) fn host() -> Identity {
    let read = |path| fs::read_to_string(path).ok();
    let tree_model = read(DEVICE_TREE_MODEL).and_then(|model| value(&model));
    let maker = tree_model.as_deref().zip(read(DEVICE_TREE_COMPATIBLE)).and_then(
        |(model, compatible)| maker(model, &compatible),
    );
    let model = tree_model.unwrap_or_else(|| DEFAULT_MODEL.to_owned());
    let info = read(MACHINE_INFO);
    let name = info
        .as_deref()
        .and_then(|info| machine_info(info, "PRETTY_HOSTNAME"))
        .or_else(|| read(HOSTNAME).and_then(|name| value(&name)));
    let chassis = info
        .as_deref()
        .and_then(|info| machine_info(info, "CHASSIS"))
        .or_else(|| read(DEVICE_TREE_CHASSIS).and_then(|chassis| value(&chassis)))
        .or_else(|| read(DMI_CHASSIS).and_then(|number| dmi_chassis(&number)));
    Identity { model, maker, name, chassis }
}

/// The SMBIOS chassis types that are phones and tablets. Laptops, convertibles
/// and detachables stay unnamed: they are computers.
fn dmi_chassis(number: &str) -> Option<String> {
    match number.trim() {
        "11" => Some("handset".to_owned()),
        "30" => Some("tablet".to_owned()),
        _ => None,
    }
}

/// The model's first word, when the first compatible's vendor prefix is that
/// word in lower case.
fn maker(model: &str, compatible: &str) -> Option<String> {
    let word = model.split_whitespace().next()?;
    let (vendor, _) = compatible.split('\0').next()?.split_once(',')?;
    (vendor == word.to_lowercase()).then(|| word.to_owned())
}

/// Replaces the image's model and device name in product properties, which
/// Android loads last.
pub(crate) fn product_properties(original: &str, identity: &Identity) -> String {
    let mut output = String::with_capacity(original.len() + 160);
    for line in original.lines() {
        if line.split_once('=').is_some_and(|(key, _)| {
            let key = key.trim();
            MODEL_PROPERTIES.contains(&key)
                || (identity.maker.is_some() && MAKER_PROPERTIES.contains(&key))
                || key == DEVICE_NAME_PROPERTY
                || key == CHASSIS_PROPERTY
        }) {
            continue;
        }
        output.push_str(line);
        output.push('\n');
    }
    for key in MODEL_PROPERTIES {
        output.push_str(&format!("{key}={}\n", identity.model));
    }
    if let Some(maker) = &identity.maker {
        for key in MAKER_PROPERTIES {
            output.push_str(&format!("{key}={maker}\n"));
        }
    }
    if let Some(name) = &identity.name {
        output.push_str(&format!("{DEVICE_NAME_PROPERTY}={name}\n"));
    }
    if let Some(chassis) = &identity.chassis {
        output.push_str(&format!("{CHASSIS_PROPERTY}={chassis}\n"));
    }
    output
}

/// A value from machine-info(5), which is environment-file syntax.
fn machine_info(info: &str, name: &str) -> Option<String> {
    let raw = info.lines().find_map(|line| {
        let (key, raw) = line.trim().split_once('=')?;
        (key.trim() == name).then_some(raw.trim())
    })?;
    let unquoted = match raw.as_bytes() {
        [b'"', .., b'"'] if raw.len() >= 2 => {
            let mut text = String::new();
            let mut escaped = false;
            for c in raw[1..raw.len() - 1].chars() {
                if escaped || c != '\\' {
                    text.push(c);
                    escaped = false;
                } else {
                    escaped = true;
                }
            }
            text
        }
        [b'\'', .., b'\''] if raw.len() >= 2 => raw[1..raw.len() - 1].to_owned(),
        _ => raw.to_owned(),
    };
    value(&unquoted)
}

/// One property line: no control characters, at most Android's length.
fn value(text: &str) -> Option<String> {
    let clean: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let mut clean = clean.trim();
    while clean.len() > VALUE_BYTES {
        let mut end = VALUE_BYTES;
        while !clean.is_char_boundary(end) {
            end -= 1;
        }
        clean = clean[..end].trim_end();
    }
    (!clean.is_empty()).then(|| clean.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_tree_model_is_cleaned() {
        assert_eq!(value("OnePlus 12R\0").as_deref(), Some("OnePlus 12R"));
        assert_eq!(value("\0\n"), None);
        let long = "é".repeat(60);
        assert!(value(&long).unwrap().len() <= VALUE_BYTES);
    }

    #[test]
    fn machine_info_reads_quoted_and_plain_values() {
        let info = "CHASSIS=handset\nPRETTY_HOSTNAME=\"Kai's \\\"phone\\\"\"\n";
        assert_eq!(machine_info(info, "PRETTY_HOSTNAME").as_deref(), Some("Kai's \"phone\""));
        assert_eq!(
            machine_info("PRETTY_HOSTNAME=Aston", "PRETTY_HOSTNAME").as_deref(),
            Some("Aston")
        );
        assert_eq!(machine_info("PRETTY_HOSTNAME=''", "PRETTY_HOSTNAME"), None);
        assert_eq!(machine_info("CHASSIS=handset", "PRETTY_HOSTNAME"), None);
        assert_eq!(machine_info(info, "CHASSIS").as_deref(), Some("handset"));
    }

    #[test]
    fn only_dmi_phones_and_tablets_are_named() {
        assert_eq!(dmi_chassis("11\n").as_deref(), Some("handset"));
        assert_eq!(dmi_chassis("30\n").as_deref(), Some("tablet"));
        for computer in ["3", "9", "10", "31", "32"] {
            assert_eq!(dmi_chassis(computer), None);
        }
    }

    #[test]
    fn replaces_the_image_identity_and_keeps_everything_else() {
        let identity = Identity {
            model: "OnePlus 12R".into(),
            maker: Some("OnePlus".into()),
            name: Some("AstonDenial".into()),
            chassis: Some("handset".into()),
        };
        let input = "# image\nro.product.product.model=Cuttlefish arm64 phone\nro.product.product.brand=generic\nro.product.product.name=aosp_cf\n";
        let result = product_properties(input, &identity);
        assert_eq!(
            result,
            "# image\nro.product.product.name=aosp_cf\nro.product.model=OnePlus 12R\nro.product.product.model=OnePlus 12R\nro.product.manufacturer=OnePlus\nro.product.product.manufacturer=OnePlus\nro.product.brand=OnePlus\nro.product.product.brand=OnePlus\nro.droidloom.device_name=AstonDenial\nro.droidloom.chassis=handset\n"
        );
        assert_eq!(product_properties(&result, &identity), result);
        let unnamed = Identity {
            model: DEFAULT_MODEL.into(),
            maker: None,
            name: None,
            chassis: None,
        };
        let result = product_properties(input, &unnamed);
        assert!(!result.contains(DEVICE_NAME_PROPERTY));
        assert!(result.contains("ro.product.product.brand=generic\n"));
    }

    #[test]
    fn maker_needs_the_compatible_vendor() {
        let compatible = "oneplus,iceland\0qcom,kaanapali\0";
        assert_eq!(maker("OnePlus Pad 4", compatible).as_deref(), Some("OnePlus"));
        assert_eq!(maker("Pad 4", compatible), None);
        assert_eq!(maker("OnePlus Pad 4", "qcom,kaanapali\0"), None);
        assert_eq!(maker("OnePlus Pad 4", "oneplus\0"), None);
    }
}
