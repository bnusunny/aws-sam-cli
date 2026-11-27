//! Python `int` arithmetic the round trip needs: parse digits in base 2/8/10/16 and
//! format them back (`format(v, 'x')`, zero padding), at any size as Python does.

/// A signed integer of any size: sign and little-endian base-2^32 limbs (no trailing
/// zero limbs; zero is not negative).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Big {
    neg: bool,
    mag: Vec<u32>,
}

impl Big {
    pub fn from_u64(v: u64) -> Big {
        let mut b = Big {
            neg: false,
            mag: vec![v as u32, (v >> 32) as u32],
        };
        b.trim();
        b
    }

    fn trim(&mut self) {
        while self.mag.last() == Some(&0) {
            self.mag.pop();
        }
        if self.mag.is_empty() {
            self.neg = false;
        }
    }

    pub fn is_zero(&self) -> bool {
        self.mag.is_empty()
    }

    pub fn is_neg(&self) -> bool {
        self.neg
    }

    /// `int(digits, base)` for digits already checked to be valid in `base`.
    pub fn parse(digits: &str, base: u32, neg: bool) -> Option<Big> {
        if digits.is_empty() {
            return None;
        }
        let mut mag: Vec<u32> = Vec::new();
        for c in digits.chars() {
            let d = c.to_digit(base)?;
            let mut carry = d as u64;
            for limb in mag.iter_mut() {
                let v = (*limb as u64) * base as u64 + carry;
                *limb = v as u32;
                carry = v >> 32;
            }
            if carry > 0 {
                mag.push(carry as u32);
            }
        }
        let mut b = Big { neg, mag };
        b.trim();
        Some(b)
    }

    pub fn negate(mut self) -> Big {
        self.neg = !self.neg;
        self.trim();
        self
    }

    /// Multiply by a small factor and add a small (non-negative) value to the magnitude.
    pub fn mul_add(&self, m: u32, a: u32) -> Big {
        let mut mag = Vec::with_capacity(self.mag.len() + 1);
        let mut carry = a as u64;
        for &limb in &self.mag {
            let v = limb as u64 * m as u64 + carry;
            mag.push(v as u32);
            carry = v >> 32;
        }
        if carry > 0 {
            mag.push(carry as u32);
        }
        let mut b = Big { neg: self.neg, mag };
        b.trim();
        b
    }

    /// The magnitude's digits in `base` (lower-case), at least "0".
    fn digits(&self, base: u32) -> String {
        if self.mag.is_empty() {
            return "0".into();
        }
        let mut mag = self.mag.clone();
        let mut out = Vec::new();
        while !mag.is_empty() {
            let mut rem = 0u64;
            for limb in mag.iter_mut().rev() {
                let v = (rem << 32) | *limb as u64;
                *limb = (v / base as u64) as u32;
                rem = v % base as u64;
            }
            while mag.last() == Some(&0) {
                mag.pop();
            }
            out.push(char::from_digit(rem as u32, base).expect("digit"));
        }
        out.iter().rev().collect()
    }

    /// `f'{v:0{width}<base>}'` / `format(v, '<base>')`: sign, then the digits zero-padded
    /// so the whole is at least `width` long.
    pub fn format(&self, base: u32, upper: bool, width: Option<usize>) -> String {
        let mut d = self.digits(base);
        if upper {
            d = d.to_ascii_uppercase();
        }
        let sign = if self.neg { "-" } else { "" };
        let w = width.unwrap_or(0);
        let pad = w.saturating_sub(sign.len() + d.len());
        format!("{sign}{}{d}", "0".repeat(pad))
    }

    pub fn to_f64(&self) -> f64 {
        let mut v = 0f64;
        for &limb in self.mag.iter().rev() {
            v = v * 4294967296.0 + limb as f64;
        }
        if self.neg {
            -v
        } else {
            v
        }
    }
}

/// A Python number for `==` (int, bool or float).
#[derive(Debug, Clone)]
pub enum Num {
    Int(Big),
    Float(f64),
}

impl Num {
    pub fn eq(&self, other: &Num) -> bool {
        match (self, other) {
            (Num::Int(a), Num::Int(b)) => a == b,
            (Num::Float(a), Num::Float(b)) => a == b,
            (Num::Int(a), Num::Float(b)) | (Num::Float(b), Num::Int(a)) => {
                b.fract() == 0.0 && a.to_f64() == *b
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_format_round_trip_any_size() {
        let b = Big::parse("12345678901234567890123", 10, false).unwrap();
        assert_eq!(b.format(10, false, None), "12345678901234567890123");
        let h = Big::parse("1A", 16, true).unwrap();
        assert_eq!(h.format(16, true, None), "-1A");
        assert_eq!(
            Big::parse("7", 8, false).unwrap().format(8, false, Some(3)),
            "007"
        );
        assert_eq!(
            Big::parse("7", 10, true)
                .unwrap()
                .format(10, false, Some(3)),
            "-07"
        );
        assert!(Big::parse("0", 2, true).unwrap().format(10, false, None) == "0");
    }
}
