//! COPY/ADD --chmod. Apply symbolic clauses in order to each original mode.
use anyhow::{Result, bail, ensure};
use serde::Serialize;

#[derive(Clone, Serialize)]
pub enum Mode {
    Octal(u32),
    Symbolic(String),
}

impl Mode {
    pub fn parse(raw: &str) -> Result<Self> {
        if raw.as_bytes().first().is_some_and(u8::is_ascii_digit) {
            let mode = u32::from_str_radix(raw, 8)?;
            ensure!(mode <= 0o7777, "invalid mode {raw}");
            return Ok(Self::Octal(mode));
        }
        let mode = Self::Symbolic(raw.to_owned());
        mode.apply(0, false)?;
        Ok(mode)
    }

    pub fn apply(&self, mut mode: u32, dir: bool) -> Result<u32> {
        let raw = match self {
            Self::Octal(n) => return Ok(*n),
            Self::Symbolic(s) => s,
        };
        let executable = dir || mode & 0o111 != 0;
        for clause in raw.split(',') {
            let mut chars = clause.chars().peekable();
            let mut who = 0;
            while let Some(c) = chars.next_if(|c| matches!(c, 'u' | 'g' | 'o' | 'a')) {
                who |= match c {
                    'u' => 0o4700,
                    'g' => 0o2070,
                    'o' => 0o1007,
                    _ => 0o7777,
                };
            }
            if who == 0 {
                who = 0o7777;
            }
            ensure!(chars.peek().is_some(), "missing operator in chmod {raw}");
            while let Some(op) = chars.next() {
                ensure!(matches!(op, '+' | '-' | '='), "invalid chmod {raw}");
                let mut bits = 0;
                let mut copied = false;
                let mut count = 0;
                while let Some(p) = chars.next_if(|c| !matches!(c, '+' | '-' | '=')) {
                    count += 1;
                    bits |= match p {
                        'r' => 0o444,
                        'w' => 0o222,
                        'x' => 0o111,
                        'X' => {
                            if executable {
                                0o111
                            } else {
                                0
                            }
                        }
                        's' => 0o6000,
                        't' => 0o1000,
                        'u' | 'g' | 'o' => {
                            copied = true;
                            let shift = match p {
                                'u' => 6,
                                'g' => 3,
                                _ => 0,
                            };
                            ((mode >> shift) & 7) * 0o111
                        }
                        _ => bail!("invalid chmod {raw}"),
                    };
                }
                ensure!(!copied || count == 1, "invalid chmod {raw}");
                mode = match op {
                    '+' => mode | (bits & who),
                    '-' => mode & !(bits & who),
                    _ => (mode & !who) | (bits & who),
                };
            }
        }
        Ok(mode)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn symbolic_clauses() {
        for (text, before, dir, expected) in [
            ("a+x", 0o644, false, 0o755),
            ("u=rw,g=r", 0o777, false, 0o647),
            ("a=rX", 0o666, false, 0o444),
            ("a=rX", 0o666, true, 0o555),
            ("g=u,o=g", 0o640, false, 0o666),
            ("u+s,g-w", 0o775, false, 0o4755),
        ] {
            assert_eq!(
                Mode::parse(text).unwrap().apply(before, dir).unwrap(),
                expected
            );
        }
        for bad in ["u", "a+w,b-z", "888", "", "ugo+r,"] {
            assert!(Mode::parse(bad).is_err());
        }
    }
}
