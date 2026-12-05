//! /system.spec: what this machine runs. One directive per line:
//!
//!   component NAME PACKAGE BINARY       a program built from /src (cargo package, binary)
//!   package NAME BINARY                 a prompt package's program (cargo package NAME):
//!                                       built like a component, but never run as root
//!   service NAME exec PROGRAM [ARGS]    a daemon svcd keeps running
//!   service NAME restart always|on-failure|never
//!   service NAME health PROGRAM [ARGS]  exits 0 when the service is healthy
//!   check PROGRAM [ARGS]                must exit 0 for a generation to be kept
//!
//! `#` starts a comment. Names are letters, digits, '-' and '_'.

use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Service {
    pub exec: Vec<String>,
    pub restart: String,
    pub health: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Spec {
    /// name -> (cargo package, binary)
    pub components: BTreeMap<String, (String, String)>,
    /// Binaries of prompt packages: /current/bin runs them as an unprivileged user.
    pub unprivileged: BTreeSet<String>,
    pub services: BTreeMap<String, Service>,
    pub checks: Vec<Vec<String>>,
}

pub fn valid_name(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Split a line into words; "double quotes" keep spaces together.
fn words(line: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let (mut quoted, mut any) = (false, false);
    for c in line.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                any = true;
            }
            c if c.is_whitespace() && !quoted => {
                if any {
                    out.push(std::mem::take(&mut cur));
                    any = false;
                }
            }
            c => {
                cur.push(c);
                any = true;
            }
        }
    }
    if quoted {
        return Err("unclosed quote".into());
    }
    if any {
        out.push(cur);
    }
    Ok(out)
}

fn program(args: &[String]) -> Result<Vec<String>, String> {
    let first = args.first().ok_or("a program is missing")?;
    if !first.starts_with('/') {
        return Err(format!("{} must be an absolute path", first));
    }
    Ok(args.to_vec())
}

impl Spec {
    pub fn parse(text: &str) -> Result<Spec, String> {
        let mut s = Spec::default();
        for (n, raw) in text.lines().enumerate() {
            let line = raw.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            let at = |e: String| format!("system.spec line {}: {}", n.saturating_add(1), e);
            let w = words(line).map_err(at)?;
            let word = |i: usize| w.get(i).map(String::as_str).unwrap_or("");
            match word(0) {
                "component" => {
                    if w.len() != 4 || !valid_name(word(1)) || !valid_name(word(2)) || !valid_name(word(3)) {
                        return Err(at("component NAME PACKAGE BINARY".into()));
                    }
                    s.components.insert(word(1).into(), (word(2).into(), word(3).into()));
                }
                "package" => {
                    if w.len() != 3 || !valid_name(word(1)) || !valid_name(word(2)) {
                        return Err(at("package NAME BINARY".into()));
                    }
                    s.components.insert(word(1).into(), (word(1).into(), word(2).into()));
                    s.unprivileged.insert(word(2).into());
                }
                "service" => {
                    let name = word(1);
                    if !valid_name(name) {
                        return Err(at("service NAME ...".into()));
                    }
                    let svc = s.services.entry(name.into()).or_insert_with(|| Service { restart: "on-failure".into(), ..Service::default() });
                    let rest: Vec<String> = w.iter().skip(3).cloned().collect();
                    match word(2) {
                        "exec" => svc.exec = program(&rest).map_err(at)?,
                        "health" => svc.health = program(&rest).map_err(at)?,
                        "restart" if matches!(word(3), "always" | "on-failure" | "never") && w.len() == 4 => svc.restart = word(3).into(),
                        _ => return Err(at("service NAME exec|restart|health ...".into())),
                    }
                }
                "check" => s.checks.push(program(&w.iter().skip(1).cloned().collect::<Vec<_>>()).map_err(at)?),
                other => return Err(at(format!("unknown directive {:?}", other))),
            }
        }
        for (name, svc) in &s.services {
            if svc.exec.is_empty() {
                return Err(format!("system.spec: service {} has no exec line", name));
            }
        }
        Ok(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_spec_parses() {
        let s = Spec::parse(
            "# comment\ncomponent term term asta-term\nservice web exec /current/bin/web --port \"80 80\"\nservice web restart always\ncheck /current/bin/asta-cli -c \"show version\"\n",
        );
        let s = s.unwrap_or_default();
        assert_eq!(s.components.get("term"), Some(&("term".into(), "asta-term".into())));
        let web = s.services.get("web").cloned().unwrap_or_default();
        assert_eq!(web.exec, vec!["/current/bin/web", "--port", "80 80"]);
        assert_eq!(web.restart, "always");
        assert_eq!(s.checks.len(), 1);
    }

    #[test]
    fn mistakes_are_reported_with_line_numbers() {
        for bad in ["component a b", "service x exec relative/path", "frobnicate", "service x restart sometimes", "check \"unclosed", "service y health /bin/true"] {
            let e = Spec::parse(bad).err().unwrap_or_default();
            assert!(e.contains("system.spec"), "{}: {}", bad, e);
        }
        assert!(Spec::parse("component ../x a b").is_err());
    }
}
