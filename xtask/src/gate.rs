//! The decision of the `gate` job in `.github/workflows/ci.yml`.
//!
//! The job hands over the results of the jobs it needs, as GitHub writes
//! them: `{"verify": {"result": "success", "outputs": {}}, ...}`. The gate
//! passes when every one of them is `success`, and on nothing else.
//!
//! It first listed the results that fail: `failure`, `cancelled`, `skipped`.
//! On 2026-12-21 a job that never got a runner ended as `abandoned`, a word
//! that was not on the list, and the gate passed. A list of what passes
//! cannot be outrun that way.

use crate::json::Json;

/// `Ok` with a line to print when every needed job succeeded, `Err` with the
/// reason otherwise.
pub fn check(needs: &str) -> Result<String, String> {
    let needs = Json::parse(needs).map_err(|e| format!("gate: the results are not JSON: {e}"))?;
    let Json::Object(jobs) = needs else {
        return Err("gate: the results are not a JSON object".to_string());
    };
    if jobs.is_empty() {
        return Err("gate: no job to wait for, so nothing was checked".to_string());
    }
    let not_passed: Vec<String> = jobs
        .iter()
        .filter_map(|(job, value)| match value.get("result").and_then(Json::as_str) {
            Some("success") => None,
            Some(other) => Some(format!("  {job}: {other}")),
            None => Some(format!("  {job}: no result")),
        })
        .collect();
    if not_passed.is_empty() {
        let names: Vec<&str> = jobs.iter().map(|(job, _)| job.as_str()).collect();
        Ok(format!("gate: {} of {} jobs succeeded: {}", jobs.len(), jobs.len(), names.join(", ")))
    } else {
        Err(format!("gate: these jobs did not end in `success`:\n{}", not_passed.join("\n")))
    }
}

#[cfg(test)]
mod tests {
    use super::check;

    fn needs(results: &[(&str, &str)]) -> String {
        let members: Vec<String> = results
            .iter()
            .map(|(job, result)| {
                format!("\"{job}\": {{\"result\": \"{result}\", \"outputs\": {{}}}}")
            })
            .collect();
        format!("{{{}}}", members.join(", "))
    }

    #[test]
    fn every_job_succeeded() {
        let note = check(&needs(&[("verify", "success"), ("msrv", "success")])).unwrap();
        assert!(note.contains("2 of 2") && note.contains("verify, msrv"), "{note}");
    }

    #[test]
    fn any_other_result_fails() {
        // The last three are not results GitHub documents. The gate does not
        // have to know a word to refuse it.
        for result in ["failure", "cancelled", "skipped", "abandoned", "neutral", "", "Success"] {
            let why = check(&needs(&[("verify", "success"), ("miri", result)])).unwrap_err();
            assert!(why.contains(&format!("miri: {result}")), "`{result}`: {why}");
            assert!(!why.contains("verify"), "`{result}`: {why}");
        }
    }

    #[test]
    fn the_run_that_passed_with_an_abandoned_job_fails() {
        // What the gate was given on main, run 50883522512, verbatim.
        let given = r#"{
  "verify": {
    "result": "abandoned",
    "outputs": {}
  },
  "msrv": {
    "result": "success",
    "outputs": {}
  },
  "miri": {
    "result": "success",
    "outputs": {}
  },
  "asan": {
    "result": "success",
    "outputs": {}
  },
  "tsan": {
    "result": "success",
    "outputs": {}
  }
}"#;
        assert_eq!(
            check(given).unwrap_err(),
            "gate: these jobs did not end in `success`:\n  verify: abandoned"
        );
    }

    #[test]
    fn nothing_to_check_is_not_a_pass() {
        for given in ["{}", "", "[]", "null", "\"success\"", "{\"verify\": {}}", "{\"verify\": 1}"]
        {
            assert!(check(given).is_err(), "`{given}` passed");
        }
        // A result that is not a string is not `success` either.
        assert!(check("{\"verify\": {\"result\": true}}").is_err());
    }
}
