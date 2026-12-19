//! Lean terms as a small tree, rendered with explicit parentheses and `;` so that layout never
//! changes meaning: every compound subterm in argument or operand position is parenthesized,
//! every `let` ends with `;`, and nested `match`es are always parenthesized.

#[derive(Clone, Debug)]
pub enum L {
    /// Rendered verbatim. Must already be atomic (an identifier, literal or parenthesized term).
    A(String),
    /// Function application: head then arguments.
    App(Box<L>, Vec<L>),
    /// Binary operator, always parenthesized.
    Op(Box<L>, &'static str, Box<L>),
    /// Prefix Boolean negation.
    Not(Box<L>),
    /// `let pat := value; body`.
    Let(String, Box<L>, Box<L>),
    If(Box<L>, Box<L>, Box<L>),
    /// `match s1, s2 with | p1, p2 => body ...`. A pattern string holds the alternatives already
    /// joined by ` | `.
    Match(Vec<L>, Vec<(String, L)>),
    /// `fun p1 p2 => body`.
    Fun(Vec<String>, Box<L>),
    Tuple(Vec<L>),
    List(Vec<L>),
}

impl L {
    pub fn a(s: impl Into<String>) -> L {
        L::A(s.into())
    }

    pub fn app(head: impl Into<String>, args: Vec<L>) -> L {
        if args.is_empty() {
            L::A(head.into())
        } else {
            L::App(Box::new(L::A(head.into())), args)
        }
    }

    fn atomic(&self) -> bool {
        matches!(self, L::A(_) | L::Op(..) | L::Tuple(_) | L::List(_))
    }
}

fn pad(n: usize) -> String {
    " ".repeat(n)
}

/// Render as an argument or operand: parenthesized unless atomic.
fn arg(l: &L, ind: usize) -> String {
    if l.atomic() {
        render(l, ind)
    } else {
        format!("({})", render(l, ind + 1))
    }
}

/// Render in a position that extends to the end of the enclosing term (a definition body, a
/// `let` body, a branch or an arm). A `match` is still parenthesized so its alternatives cannot
/// absorb those of an enclosing `match`.
fn tail(l: &L, ind: usize) -> String {
    match l {
        L::Match(..) => format!("({})", render(l, ind + 1)),
        _ => render(l, ind),
    }
}

pub fn render(l: &L, ind: usize) -> String {
    match l {
        L::A(s) => s.clone(),
        L::App(head, args) => {
            let mut out = arg(head, ind);
            for a in args {
                out.push(' ');
                out.push_str(&arg(a, ind + 2));
            }
            out
        }
        L::Op(a, op, b) => format!("({} {op} {})", arg(a, ind + 1), arg(b, ind + 1)),
        L::Not(a) => format!("!{}", arg(a, ind + 1)),
        L::Let(p, v, b) => format!(
            "let {p} := {};\n{}{}",
            tail(v, ind + 2),
            pad(ind),
            tail(b, ind)
        ),
        L::If(c, t, e) => format!(
            "if {} then\n{}{}\n{}else\n{}{}",
            tail(c, ind + 3),
            pad(ind + 2),
            tail(t, ind + 2),
            pad(ind),
            pad(ind + 2),
            tail(e, ind + 2)
        ),
        L::Match(scrutinees, arms) => {
            let s: Vec<String> = scrutinees.iter().map(|x| arg(x, ind + 6)).collect();
            let mut out = format!("match {} with", s.join(", "));
            for (p, body) in arms {
                out.push_str(&format!(
                    "\n{}| {p} =>\n{}{}",
                    pad(ind),
                    pad(ind + 4),
                    tail(body, ind + 4)
                ));
            }
            out
        }
        L::Fun(ps, body) => format!(
            "fun {} =>\n{}{}",
            ps.join(" "),
            pad(ind + 2),
            tail(body, ind + 2)
        ),
        L::Tuple(xs) if xs.is_empty() => "()".into(),
        L::Tuple(xs) => {
            let parts: Vec<String> = xs.iter().map(|x| arg(x, ind + 1)).collect();
            format!("({})", parts.join(", "))
        }
        L::List(xs) => {
            let parts: Vec<String> = xs.iter().map(|x| arg(x, ind + 1)).collect();
            format!("[{}]", parts.join(", "))
        }
    }
}
