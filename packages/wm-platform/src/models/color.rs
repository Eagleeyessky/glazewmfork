use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize};

#[derive(Debug, Clone, Eq, PartialEq, Serialize)]
pub struct Color {
  pub r: u8,
  pub g: u8,
  pub b: u8,
  pub a: u8,
}

impl Color {
  /// Converts the RGB channels to a Win32 `COLORREF` (`0x00BBGGRR`).
  #[must_use]
  pub const fn to_bgr(&self) -> u32 {
    (self.b as u32) << 16 | (self.g as u32) << 8 | (self.r as u32)
  }
}

impl FromStr for Color {
  type Err = crate::ParseError;

  fn from_str(unparsed: &str) -> Result<Self, crate::ParseError> {
    let bytes = unparsed.as_bytes();
    if bytes.first() != Some(&b'#') || !unparsed.is_ascii() {
      return Err(crate::ParseError::Color(unparsed.to_string()));
    }

    if bytes.len() != 7 && bytes.len() != 9 {
      return Err(crate::ParseError::Color(unparsed.to_string()));
    }

    let parse_hex = |slice: &str| -> Result<u8, crate::ParseError> {
      u8::from_str_radix(slice, 16)
        .map_err(|_| crate::ParseError::Color(unparsed.to_string()))
    };

    let r = parse_hex(&unparsed[1..3])?;
    let g = parse_hex(&unparsed[3..5])?;
    let b = parse_hex(&unparsed[5..7])?;
    let a = if bytes.len() == 9 {
      parse_hex(&unparsed[7..9])?
    } else {
      255
    };

    Ok(Self { r, g, b, a })
  }
}

/// Deserialize a `Color` from either a string or a struct.
impl<'de> Deserialize<'de> for Color {
  fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
  where
    D: Deserializer<'de>,
  {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum ColorDe {
      Struct { r: u8, g: u8, b: u8, a: u8 },
      String(String),
    }

    match ColorDe::deserialize(deserializer)? {
      ColorDe::Struct { r, g, b, a } => Ok(Self { r, g, b, a }),
      ColorDe::String(str) => {
        Self::from_str(&str).map_err(serde::de::Error::custom)
      }
    }
  }
}

#[cfg(test)]
mod tests {
  use std::str::FromStr;

  use super::Color;

  #[test]
  fn parses_valid_hex_colors_and_converts_to_bgr() {
    let rgb = Color::from_str("#1a2b3c").unwrap();
    assert_eq!(
      rgb,
      Color {
        r: 0x1a,
        g: 0x2b,
        b: 0x3c,
        a: 0xff
      }
    );
    assert_eq!(rgb.to_bgr(), 0x003c_2b1a);

    let rgba = Color::from_str("#11223344").unwrap();
    assert_eq!(
      rgba,
      Color {
        r: 0x11,
        g: 0x22,
        b: 0x33,
        a: 0x44
      }
    );
    assert_eq!(rgba.to_bgr(), 0x0033_2211);
  }

  #[test]
  fn rejects_invalid_and_utf8_colors_without_panicking() {
    for invalid in [
      "",
      "#",
      "#fff",
      "#12345",
      "#123456789",
      "#🔥",
      "123456",
      "#zzzzzz",
    ] {
      assert!(
        Color::from_str(invalid).is_err(),
        "expected error for {invalid:?}"
      );
    }
  }
}
