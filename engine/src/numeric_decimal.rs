//! Decimal token rounding is independent of the f64 used by decimal columns.
#[derive(Debug, Clone, PartialEq)]
pub struct DecimalBound {
    text: String,
    pub(crate) approximate: f64,
    pub(crate) floor: i128,
    pub(crate) ceil: i128,
}

impl DecimalBound {
    /// The approximation used when the indexed column stores decimal values.
    pub fn as_f64(&self) -> f64 {
        self.approximate
    }

    pub(crate) fn parse(text: &str) -> Result<Self, &'static str> {
        let approximate = text.parse().map_err(|_| "Invalid decimal bound")?;
        let (mantissa, exponent) = match text.split_once(['e', 'E']) {
            Some((mantissa, exponent)) => (mantissa, parse_exponent(exponent)?),
            None => (text, 0),
        };
        let negative = mantissa.starts_with('-');
        let mantissa = mantissa.strip_prefix(['-', '+']).unwrap_or(mantissa);
        let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
        if whole.is_empty() && fraction.is_empty()
            || !whole
                .bytes()
                .chain(fraction.bytes())
                .all(|b| b.is_ascii_digit())
        {
            return Err("Invalid decimal bound");
        }
        let digits = whole.bytes().chain(fraction.bytes());
        let (floor, ceil) = if let Some(first) = digits.clone().position(|b| b != b'0') {
            let position = (whole.len() as i128).saturating_add(exponent);
            let places = position.saturating_sub(first as i128);
            // At most 39 digits of arithmetic, regardless of exponent size.
            let magnitude = if places > 39 {
                u128::MAX
            } else {
                digits
                    .clone()
                    .skip(first)
                    .chain(std::iter::repeat(b'0'))
                    .take(places.max(0) as usize)
                    .fold(0u128, |value, digit| {
                        value
                            .saturating_mul(10)
                            .saturating_add((digit - b'0') as u128)
                    })
            };
            let fractional = digits
                .enumerate()
                .any(|(i, digit)| i as i128 >= position && digit != b'0');
            directed_integers(magnitude, negative, fractional)
        } else {
            (0, 0)
        };
        Ok(Self {
            text: text.to_owned(),
            approximate,
            floor,
            ceil,
        })
    }
}

fn directed_integers(magnitude: u128, negative: bool, fractional: bool) -> (i128, i128) {
    let truncated = if negative {
        if magnitude >= 1u128 << 127 {
            i128::MIN
        } else {
            -(magnitude as i128)
        }
    } else {
        magnitude.min(i128::MAX as u128) as i128
    };
    if negative {
        (truncated.saturating_sub(i128::from(fractional)), truncated)
    } else {
        (truncated, truncated.saturating_add(i128::from(fractional)))
    }
}

fn parse_exponent(text: &str) -> Result<i128, &'static str> {
    let negative = text.starts_with('-');
    let digits = text.strip_prefix(['-', '+']).unwrap_or(text);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err("Invalid decimal exponent");
    }
    Ok(digits.bytes().fold(0i128, |value, digit| {
        let shifted = value.saturating_mul(10);
        if negative {
            shifted.saturating_sub((digit - b'0') as i128)
        } else {
            shifted.saturating_add((digit - b'0') as i128)
        }
    }))
}

impl std::fmt::Display for DecimalBound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}
