//! `--private NAME` to one app instance (pid plus start time).

use freefall_client_core::privacy::TargetBinding;

#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub binding: TargetBinding,
    /// Bundle id, app name, executable name.
    pub names: Vec<String>,
}

/// The one instance `query` names (case ignored), or `pid:N`.
pub fn resolve(query: &str, candidates: &[Candidate]) -> Result<TargetBinding, String> {
    let q = query.trim();
    if q.is_empty() {
        return Err("--private needs an app name".into());
    }
    let pid = match q.strip_prefix("pid:") {
        Some(n) => Some(n.parse::<u32>().map_err(|_| "pid:N needs a number")?),
        None => None,
    };
    let lower = q.to_lowercase();
    let mut hits: Vec<TargetBinding> = candidates
        .iter()
        .filter(|c| match pid {
            Some(p) => c.binding.pid == p,
            None => c.names.iter().any(|n| n.trim().to_lowercase() == lower),
        })
        .map(|c| c.binding)
        .collect();
    hits.sort_by_key(|b| (b.pid, b.start_time));
    hits.dedup();
    match hits.as_slice() {
        [one] => Ok(*one),
        [] => Err(format!("--private {q}: no app with a window has that name")),
        many => Err(format!(
            "--private {q}: {} running instances; pick one with --private pid:N ({})",
            many.len(),
            many.iter().map(|b| b.pid.to_string()).collect::<Vec<_>>().join(", ")
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_instance_or_nothing() {
        let c = |pid, name: &str| Candidate {
            binding: TargetBinding { pid, start_time: 1 },
            names: vec![name.into()],
        };
        let list = [c(1, "TextEdit"), c(1, "TextEdit"), c(2, "Code"), c(3, "Code")];
        assert_eq!(resolve("textedit", &list).unwrap().pid, 1);
        assert!(resolve("code", &list).unwrap_err().contains("pid:N (2, 3)"));
        assert_eq!(resolve("pid:3", &list).unwrap().pid, 3);
        assert!(resolve("Nope", &list).is_err());
        assert!(resolve(" ", &list).is_err());
    }
}
