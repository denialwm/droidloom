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
const DEFAULT_BRAND: &str = "Droidloom";
const DEFAULT_DEVICE: &str = "droidloom";
/// Android's limit for a property value, without the terminating NUL.
const VALUE_BYTES: usize = 91;
const DEVICE_BYTES: usize = 32;
const PRODUCT_PARTITIONS: [&str; 9] = [
    "bootimage",
    "system",
    "system_ext",
    "vendor",
    "odm",
    "product",
    "system_dlkm",
    "vendor_dlkm",
    "odm_dlkm",
];
const MODEL_PROPERTIES: [&str; 2] = ["ro.product.model", "ro.product.product.model"];
const MAKER_PROPERTIES: [&str; 4] = [
    "ro.product.manufacturer",
    "ro.product.product.manufacturer",
    "ro.product.brand",
    "ro.product.product.brand",
];
const DEVICE_PROPERTIES: [&str; 3] = [
    "ro.product.device",
    "ro.product.product.device",
    "ro.build.product",
];
const NAME_PROPERTIES: [&str; 2] = ["ro.product.name", "ro.product.product.name"];
pub(crate) const DEVICE_NAME_PROPERTY: &str = "ro.droidloom.device_name";
const CHASSIS_PROPERTY: &str = "ro.droidloom.chassis";

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Identity {
    pub model: String,
    pub maker: Option<String>,
    pub device: String,
    pub product: String,
    pub name: Option<String>,
    /// As hostnamectl names it; only `handset` and `tablet` matter.
    pub chassis: Option<String>,
}

impl Identity {
    pub(crate) fn brand(&self) -> &str {
        self.maker.as_deref().unwrap_or(DEFAULT_BRAND)
    }
}

pub(crate) fn host() -> Identity {
    let read = |path| fs::read_to_string(path).ok();
    let tree_model = read(DEVICE_TREE_MODEL).and_then(|model| value(&model));
    let compatible = read(DEVICE_TREE_COMPATIBLE);
    let maker = tree_model
        .as_deref()
        .zip(compatible.as_deref())
        .and_then(|(model, compatible)| maker(model, compatible));
    let device = compatible
        .as_deref()
        .and_then(device_code)
        .unwrap_or_else(|| DEFAULT_DEVICE.to_owned());
    let product = product_name(&device);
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
    Identity { model, maker, device, product, name, chassis }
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

/// The board codename from the first devicetree compatible (`vendor,board`).
fn device_code(compatible: &str) -> Option<String> {
    let (_, board) = compatible.split('\0').next()?.split_once(',')?;
    let clean: String = board
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        .collect();
    let clean = clean.trim_matches(|c| matches!(c, '_' | '-' | '.'));
    (!clean.is_empty() && clean.len() <= DEVICE_BYTES).then(|| clean.to_owned())
}

fn product_name(device: &str) -> String {
    if device == DEFAULT_DEVICE {
        DEFAULT_DEVICE.to_owned()
    } else {
        format!("{DEFAULT_DEVICE}_{device}")
    }
}

/// Maps a partition-scoped `ro.product.<partition>.<field>` property key to its
/// host-derived replacement value.
pub(crate) fn partition_property<'a>(key: &str, identity: &'a Identity) -> Option<&'a str> {
    let field = if let Some(rest) = key.strip_prefix("ro.product.") {
        match rest.split_once('.') {
            Some((partition, field)) if PRODUCT_PARTITIONS.contains(&partition) => field,
            None => rest,
            Some(_) => return None,
        }
    } else if key == "ro.build.product" {
        return Some(identity.device.as_str());
    } else {
        return None;
    };
    match field {
        "brand" | "manufacturer" => Some(identity.brand()),
        "model" => Some(identity.model.as_str()),
        "device" => Some(identity.device.as_str()),
        "name" => Some(identity.product.as_str()),
        _ => None,
    }
}

/// Replaces the image's model, brand, device, product name, and device name in
/// product properties, which Android loads last.
pub(crate) fn product_properties(original: &str, identity: &Identity) -> String {
    let mut output = String::with_capacity(original.len() + 256);
    for line in original.lines() {
        if line.split_once('=').is_some_and(|(key, _)| {
            let key = key.trim();
            MODEL_PROPERTIES.contains(&key)
                || MAKER_PROPERTIES.contains(&key)
                || DEVICE_PROPERTIES.contains(&key)
                || NAME_PROPERTIES.contains(&key)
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
    let brand = identity.brand();
    for key in MAKER_PROPERTIES {
        output.push_str(&format!("{key}={brand}\n"));
    }
    for key in DEVICE_PROPERTIES {
        output.push_str(&format!("{key}={}\n", identity.device));
    }
    for key in NAME_PROPERTIES {
        output.push_str(&format!("{key}={}\n", identity.product));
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
            device: "aston".into(),
            product: "droidloom_aston".into(),
            name: Some("AstonDenial".into()),
            chassis: Some("handset".into()),
        };
        let input = "# image\nro.product.product.model=Cuttlefish arm64 phone\nro.product.product.brand=generic\nro.product.product.device=vsoc_arm64_only\nro.product.product.name=aosp_cf\n";
        let result = product_properties(input, &identity);
        assert_eq!(
            result,
            "# image\nro.product.model=OnePlus 12R\nro.product.product.model=OnePlus 12R\nro.product.manufacturer=OnePlus\nro.product.product.manufacturer=OnePlus\nro.product.brand=OnePlus\nro.product.product.brand=OnePlus\nro.product.device=aston\nro.product.product.device=aston\nro.build.product=aston\nro.product.name=droidloom_aston\nro.product.product.name=droidloom_aston\nro.droidloom.device_name=AstonDenial\nro.droidloom.chassis=handset\n"
        );
        assert_eq!(product_properties(&result, &identity), result);
        let unnamed = Identity {
            model: DEFAULT_MODEL.into(),
            maker: None,
            device: DEFAULT_DEVICE.into(),
            product: DEFAULT_DEVICE.into(),
            name: None,
            chassis: None,
        };
        let result = product_properties(input, &unnamed);
        assert!(!result.contains(DEVICE_NAME_PROPERTY));
        assert!(result.contains("ro.product.product.brand=Droidloom\n"));
        assert!(result.contains("ro.product.product.device=droidloom\n"));
        assert!(result.contains("ro.product.product.name=droidloom\n"));
    }

    #[test]
    fn maker_and_device_code_come_from_first_compatible() {
        let compatible = "oneplus,iceland\0qcom,kaanapali\0";
        assert_eq!(maker("OnePlus Pad 4", compatible).as_deref(), Some("OnePlus"));
        assert_eq!(device_code(compatible).as_deref(), Some("iceland"));
        assert_eq!(product_name("iceland"), "droidloom_iceland");
        assert_eq!(product_name("droidloom"), "droidloom");
        assert_eq!(maker("Pad 4", compatible), None);
        assert_eq!(maker("OnePlus Pad 4", "qcom,kaanapali\0"), None);
        assert_eq!(maker("OnePlus Pad 4", "oneplus\0"), None);
        assert_eq!(device_code("oneplus\0"), None);
    }
}
