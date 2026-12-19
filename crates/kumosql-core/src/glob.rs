//! Allocation-light, iterative `fnmatchcase`-style glob matching (`*`, `?`, `[...]`).

/// Match `text` against `pattern` using `*`, `?`, and `[...]` (with `!` or `^` negation).
/// Runs iteratively without regex compilation or exponential backtracking.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    glob_at(&p, 0, &t, 0)
}

fn glob_at(p: &[char], mut pi: usize, t: &[char], mut ti: usize) -> bool {
    let mut star: Option<(usize, usize)> = None;
    loop {
        if pi < p.len() {
            match p[pi] {
                '*' => {
                    star = Some((pi, ti));
                    pi += 1;
                    continue;
                }
                '?' if ti < t.len() => {
                    pi += 1;
                    ti += 1;
                    continue;
                }
                '[' => {
                    if let Some((matched, next)) = class_match(p, pi, t.get(ti).copied()) {
                        if matched {
                            pi = next;
                            ti += 1;
                            continue;
                        }
                    } else if ti < t.len() && t[ti] == '[' {
                        // Unclosed bracket is treated as a literal '['.
                        pi += 1;
                        ti += 1;
                        continue;
                    }
                }
                c if ti < t.len() && t[ti] == c => {
                    pi += 1;
                    ti += 1;
                    continue;
                }
                _ => {}
            }
        } else if ti == t.len() {
            return true;
        }
        match star {
            Some((spi, sti)) if sti < t.len() => {
                star = Some((spi, sti + 1));
                pi = spi + 1;
                ti = sti + 1;
            }
            _ => return false,
        }
    }
}

fn class_match(p: &[char], start: usize, c: Option<char>) -> Option<(bool, usize)> {
    let mut i = start + 1;
    let negate = i < p.len() && (p[i] == '!' || p[i] == '^');
    if negate {
        i += 1;
    }
    let first = i;
    let mut matched = false;
    while i < p.len() && (p[i] != ']' || i == first) {
        if i + 2 < p.len() && p[i + 1] == '-' && p[i + 2] != ']' {
            if let Some(ch) = c {
                if p[i] <= ch && ch <= p[i + 2] {
                    matched = true;
                }
            }
            i += 3;
        } else {
            if c == Some(p[i]) {
                matched = true;
            }
            i += 1;
        }
    }
    if i >= p.len() {
        return None;
    }
    c?;
    Some((matched != negate, i + 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_match_wildcards_and_classes() {
        assert!(glob_match("stg_*_v?", "stg_orders_v2"));
        assert!(!glob_match("stg_*_v?", "stg_orders_v12"));
        assert!(glob_match("tbl_[0-9][!a-z]", "tbl_4Z"));
        assert!(!glob_match("tbl_[0-9][!a-z]", "tbl_4z"));
        assert!(glob_match("[unclosed", "[unclosed"));
    }
}
