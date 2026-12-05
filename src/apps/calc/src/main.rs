//! asta-calc: a calculator. Click the buttons or type: digits, + - * /,
//! Enter or = to finish, Backspace to correct, Escape to clear.

#![forbid(unsafe_code)]

use gui::app::{self, App, Widget};
use gui::keys::{self, Mods};

#[derive(Clone, Copy, Debug, PartialEq)]
enum Op {
    Add,
    Sub,
    Mul,
    Div,
}

impl Op {
    fn symbol(self) -> char {
        match self {
            Op::Add => '+',
            Op::Sub => '−',
            Op::Mul => '×',
            Op::Div => '÷',
        }
    }
    fn apply(self, a: f64, b: f64) -> Option<f64> {
        let r = match self {
            Op::Add => a + b,
            Op::Sub => a - b,
            Op::Mul => a * b,
            Op::Div if b == 0.0 => return None,
            Op::Div => a / b,
        };
        r.is_finite().then_some(r)
    }
}

#[derive(Clone, Debug)]
enum Msg {
    Digit(char),
    Point,
    Op(Op),
    Equals,
    Clear,
    Negate,
    Percent,
    Back,
}

#[derive(Default)]
struct Calc {
    entry: String,
    acc: Option<f64>,
    op: Option<Op>,
    history: String,
    error: bool,
    fresh: bool, // the entry shows a result; typing starts a new number
}

/// Up to 12 significant digits, without trailing zeros.
fn format(v: f64) -> String {
    if v == 0.0 {
        return "0".into();
    }
    let mag = v.abs().log10().floor();
    if !(-6.0..=12.0).contains(&mag) {
        return format!("{:e}", v);
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "mag is between -6 and 12")]
    let decimals = (11.0 - mag).clamp(0.0, 12.0) as usize;
    let s = format!("{:.*}", decimals, v);
    let s = if s.contains('.') { s.trim_end_matches('0').trim_end_matches('.').to_string() } else { s };
    if s == "-0" { "0".into() } else { s }
}

impl Calc {
    fn value(&self) -> f64 {
        self.entry.parse().unwrap_or(0.0)
    }

    fn finish(&mut self) {
        if let (Some(a), Some(op)) = (self.acc, self.op) {
            let b = self.value();
            match op.apply(a, b) {
                Some(r) => {
                    self.history = format!("{} {} {} =", format(a), op.symbol(), format(b));
                    self.entry = format(r);
                }
                None => {
                    self.history = format!("{} {} {} =", format(a), op.symbol(), format(b));
                    self.error = true;
                    self.entry.clear();
                }
            }
            self.acc = None;
            self.op = None;
            self.fresh = true;
        }
    }
}

impl App for Calc {
    type Msg = Msg;

    fn title(&self) -> String {
        "Calculator".into()
    }

    fn view(&self) -> Widget<Msg> {
        let b = |label: &str, msg: Msg| (1, Widget::Button { label: label.into(), msg, accent: false });
        let op = |label: &str, o: Op| (1, Widget::Button { label: label.into(), msg: Msg::Op(o), accent: true });
        let shown = if self.error {
            "Error".to_string()
        } else if self.entry.is_empty() {
            "0".to_string()
        } else {
            self.entry.clone()
        };
        let small = match (self.acc, self.op) {
            (Some(a), Some(o)) => format!("{} {}", format(a), o.symbol()),
            _ => self.history.clone(),
        };
        Widget::Column(vec![
            (2, Widget::Display { text: shown, small }),
            (1, Widget::Row(vec![b("C", Msg::Clear), b("±", Msg::Negate), b("%", Msg::Percent), op("÷", Op::Div)])),
            (1, Widget::Row(vec![b("7", Msg::Digit('7')), b("8", Msg::Digit('8')), b("9", Msg::Digit('9')), op("×", Op::Mul)])),
            (1, Widget::Row(vec![b("4", Msg::Digit('4')), b("5", Msg::Digit('5')), b("6", Msg::Digit('6')), op("−", Op::Sub)])),
            (1, Widget::Row(vec![b("1", Msg::Digit('1')), b("2", Msg::Digit('2')), b("3", Msg::Digit('3')), op("+", Op::Add)])),
            (1, Widget::Row(vec![(2, Widget::Button { label: "0".into(), msg: Msg::Digit('0'), accent: false }), b(".", Msg::Point), (1, Widget::Button { label: "=".into(), msg: Msg::Equals, accent: true })])),
        ])
    }

    fn update(&mut self, msg: Msg) {
        if self.error && !matches!(msg, Msg::Clear) {
            self.error = false;
            self.entry.clear();
        }
        match msg {
            Msg::Digit(d) => {
                if self.fresh {
                    self.entry.clear();
                    self.fresh = false;
                }
                if self.entry == "0" {
                    self.entry.clear();
                }
                if self.entry.len() < 15 {
                    self.entry.push(d);
                }
            }
            Msg::Point => {
                if self.fresh {
                    self.entry.clear();
                    self.fresh = false;
                }
                if !self.entry.contains('.') {
                    if self.entry.is_empty() {
                        self.entry.push('0');
                    }
                    self.entry.push('.');
                }
            }
            Msg::Op(o) => {
                if self.acc.is_some() && !self.entry.is_empty() && !self.fresh {
                    self.finish();
                }
                if self.error {
                    return;
                }
                self.acc = Some(self.value());
                self.op = Some(o);
                self.entry.clear();
                self.fresh = false;
            }
            Msg::Equals => self.finish(),
            Msg::Clear => *self = Calc::default(),
            Msg::Negate => {
                if let Some(rest) = self.entry.strip_prefix('-') {
                    self.entry = rest.to_string();
                } else if !self.entry.is_empty() && self.entry != "0" {
                    self.entry.insert(0, '-');
                }
            }
            Msg::Percent => self.entry = format(self.value() / 100.0),
            Msg::Back => {
                self.entry.pop();
            }
        }
    }

    fn key(&self, ch: Option<char>, code: u32, _mods: Mods) -> Option<Msg> {
        match (ch, code) {
            (Some(c @ '0'..='9'), _) => Some(Msg::Digit(c)),
            (Some('.'), _) => Some(Msg::Point),
            (Some('+'), _) => Some(Msg::Op(Op::Add)),
            (Some('-'), _) => Some(Msg::Op(Op::Sub)),
            (Some('*'), _) => Some(Msg::Op(Op::Mul)),
            (Some('/'), _) => Some(Msg::Op(Op::Div)),
            (Some('='), _) | (_, keys::ENTER) | (_, keys::KP_ENTER) => Some(Msg::Equals),
            (Some('%'), _) => Some(Msg::Percent),
            (_, keys::BACKSPACE) => Some(Msg::Back),
            (_, keys::ESC) => Some(Msg::Clear),
            _ => None,
        }
    }

    fn state(&self) -> String {
        format!("display={}\n", if self.error { "Error".into() } else if self.entry.is_empty() { "0".into() } else { self.entry.clone() })
    }
}

fn main() {
    if let Err(e) = app::run(Calc::default(), "asta-calc", 340, 460) {
        eprintln!("asta-calc: {}", e);
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(keys: &[Msg]) -> String {
        let mut c = Calc::default();
        for k in keys {
            c.update(k.clone());
        }
        c.state()
    }

    #[test]
    fn arithmetic() {
        use Msg::*;
        assert_eq!(run(&[Digit('1'), Digit('2'), Op(super::Op::Add), Digit('3'), Digit('0'), Equals]), "display=42\n");
        assert_eq!(run(&[Digit('1'), Op(super::Op::Div), Digit('3'), Equals]), "display=0.333333333333\n");
        assert_eq!(run(&[Digit('2'), Op(super::Op::Mul), Digit('3'), Op(super::Op::Add), Digit('4'), Equals]), "display=10\n");
        assert_eq!(run(&[Digit('5'), Op(super::Op::Div), Digit('0'), Equals]), "display=Error\n");
        assert_eq!(run(&[Digit('0'), Point, Digit('1'), Op(super::Op::Add), Digit('0'), Point, Digit('2'), Equals]), "display=0.3\n");
    }
}
