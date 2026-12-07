use std::collections::BTreeSet;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const SLICES: usize = 6;
pub const ACTION_HZ: u32 = 30;
const START: &str = "<|action_start|>";
const SEP: &str = "<|action_sep|>";
const END: &str = "<|action_end|>";

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct Slice(pub [i32; 3], pub BTreeSet<String>);

pub type Batch = [Slice; SLICES];

pub fn canonical_key(name: &str) -> Result<String> {
    let lower = name.to_ascii_lowercase();
    let key = match lower.as_str() {
        "lb" | "lmb" => "LMB",
        "rb" | "rmb" => "RMB",
        "mb" | "mmb" => "MMB",
        "zero" => "0",
        "one" => "1",
        "two" => "2",
        "three" => "3",
        "four" => "4",
        "five" => "5",
        "six" => "6",
        "seven" => "7",
        "eight" => "8",
        "nine" => "9",
        "caps" | "capslock" => "capslock",
        "esc" | "escape" => "esc",
        "alt" | "lalt" => "alt",
        "ctrl" | "lctrl" => "ctrl",
        "shift" | "lshift" => "shift",
        "ralt" | "altright" => "altright",
        "rctrl" | "ctrlright" => "ctrlright",
        "rshift" | "shiftright" => "shiftright",
        "space" | "tab" | "backspace" | "enter" | "printscreen" | "insert" | "delete"
        | "pageup" | "pagedown" | "end" | "home" | "left" | "up" | "right" | "down" | "f1"
        | "f2" | "f3" | "f4" | "f5" | "f6" | "f7" | "f8" | "f9" | "f10" | "f11" | "f12" => &lower,
        _ if lower.len() == 1 && lower.as_bytes()[0].is_ascii_alphanumeric() => &lower,
        _ if lower.len() == 1 && ";=,-./`[\\]'".contains(&lower) => &lower,
        _ => bail!("Unsupported action key: {name:?}"),
    };
    Ok(key.to_owned())
}

fn split(value: i32, count: usize, index: usize) -> i32 {
    let magnitude = value.abs();
    value.signum() * (magnitude / count as i32 + i32::from(index < (magnitude as usize % count)))
}

fn thought_text(prefix: &str) -> String {
    let mut text = String::new();
    let mut remaining = prefix;
    while let Some((before, after)) = remaining.split_once("<think>") {
        text.push_str(before);
        remaining = after.split_once("</think>").map_or("", |(_, tail)| tail);
    }
    text.push_str(remaining);
    [
        "</think>",
        "<|im_start|>",
        "<|thought_start|>",
        "<|thought_end|>",
    ]
    .iter()
    .fold(text, |value, tag| value.replace(tag, ""))
    .trim()
    .to_owned()
}

pub fn parse_lumine(raw: &str) -> Result<(String, Batch)> {
    ensure!(
        raw.matches(START).count() == 1 && raw.matches(END).count() == 1,
        "Expected exactly one complete Lumine action block"
    );
    let (prefix, rest) = raw.split_once(START).context("Missing action start")?;
    let (body, trailing) = rest.split_once(END).context("Missing action end")?;
    ensure!(
        trailing.trim().is_empty(),
        "Unexpected text after Lumine action block"
    );
    let mut parts = body.split(SEP);
    let mouse = parts
        .next()
        .unwrap_or_default()
        .split_whitespace()
        .map(str::parse::<i32>)
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let [dx, dy, wheel] = mouse.as_slice() else {
        bail!("Expected dx dy wheel")
    };
    ensure!(
        (-10_000..=10_000).contains(dx)
            && (-10_000..=10_000).contains(dy)
            && (-120..=120).contains(wheel),
        "Mouse action is out of bounds"
    );
    let keys = parts
        .map(|part| {
            part.split_whitespace()
                .map(canonical_key)
                .collect::<Result<BTreeSet<_>>>()
        })
        .collect::<Result<Vec<_>>>()?;
    ensure!(
        (1..=SLICES).contains(&keys.len()),
        "Expected one through six keyboard slices"
    );
    let batch = std::array::from_fn(|index| {
        Slice(
            [
                split(*dx, SLICES, index),
                split(*dy, SLICES, index),
                if index < keys.len() {
                    split(*wheel, keys.len(), index)
                } else {
                    0
                },
            ],
            keys.get(index).cloned().unwrap_or_default(),
        )
    });
    Ok((thought_text(prefix), batch))
}

const VISION_NAMED_KEYS: &[&str] = &[
    "Zero",
    "One",
    "Two",
    "Three",
    "Four",
    "Five",
    "Six",
    "Seven",
    "Eight",
    "Nine",
    "Space",
    "Enter",
    "Esc",
    "Tab",
    "Backspace",
    "Up",
    "Down",
    "Left",
    "Right",
    "LB",
    "RB",
    "MB",
];

pub fn vision_schema() -> Value {
    let mut keys = vec![String::new()];
    keys.extend(('A'..='Z').map(|key| key.to_string()));
    keys.extend(VISION_NAMED_KEYS.iter().map(ToString::to_string));
    json!({"type":"object", "properties": {
        "action":{"type":"string","enum":["press","move_mouse","wait"]},
        "key":{"type":"string","enum":keys},
        "dx":{"type":"integer","minimum":-300,"maximum":300},
        "dy":{"type":"integer","minimum":-300,"maximum":300}
    }, "required":["action","key","dx","dy"],"additionalProperties":false})
}

#[derive(Clone, Serialize, Deserialize, Debug, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Decision {
    pub action: String,
    pub key: String,
    pub dx: i32,
    pub dy: i32,
}

impl Decision {
    pub fn batch(&self) -> Result<Option<Batch>> {
        ensure!(
            (-300..=300).contains(&self.dx) && (-300..=300).contains(&self.dy),
            "Vision mouse action is out of bounds"
        );
        let moves = self.dx != 0 || self.dy != 0;
        match self.action.as_str() {
            "wait" if !moves && self.key.is_empty() => Ok(None),
            "press"
                if !moves
                    && (VISION_NAMED_KEYS.contains(&self.key.as_str())
                        || (self.key.len() == 1
                            && self.key.as_bytes()[0].is_ascii_uppercase())) =>
            {
                let mut batch: Batch = Default::default();
                let key = canonical_key(&self.key)?;
                batch[0].1.insert(key.clone());
                batch[1].1.insert(key);
                Ok(Some(batch))
            }
            "move_mouse" if moves && self.key.is_empty() => {
                Ok(Some(std::array::from_fn(|index| {
                    Slice(
                        [
                            split(self.dx, SLICES, index),
                            split(self.dy, SLICES, index),
                            0,
                        ],
                        BTreeSet::new(),
                    )
                })))
            }
            _ => bail!("Expected one allowed key press, bounded mouse movement, or wait"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_totals_and_short_slices() {
        let (thought, action) = parse_lumine("<think>hidden</think><|thought_start|>next<|thought_end|><|action_start|>13 -7 3<|action_sep|>W<|action_sep|>LB<|action_end|>").unwrap();
        assert_eq!(thought, "next");
        assert_eq!(action[0].1, BTreeSet::from(["w".into()]));
        assert_eq!(action[1].1, BTreeSet::from(["LMB".into()]));
        assert_eq!(action[5].1, BTreeSet::new());
        for (axis, expected) in [13, -7, 3].into_iter().enumerate() {
            assert_eq!(
                action.iter().map(|slice| slice.0[axis]).sum::<i32>(),
                expected
            );
        }
        assert_eq!(action[2].0[2], 0);
    }

    #[test]
    fn rejects_invalid_protocol_and_disallowed_cloud_keys() {
        for raw in [
            "",
            "<|action_start|>0 0 0<|action_sep|>Win<|action_end|>",
            "<|action_start|>10001 0 0<|action_sep|><|action_end|>",
            "<|action_start|>0 0 0<|action_sep|><|action_end|>trailing",
        ] {
            assert!(parse_lumine(raw).is_err(), "{raw}");
        }
        for key in ["Ctrl", "F12", "Alt+Tab"] {
            assert!(
                Decision {
                    action: "press".into(),
                    key: key.into(),
                    dx: 0,
                    dy: 0
                }
                .batch()
                .is_err()
            );
        }
        assert!(
            serde_json::from_str::<Decision>(r#"{"action":"wait","key":"","dx":true,"dy":0}"#)
                .is_err()
        );
    }
}
