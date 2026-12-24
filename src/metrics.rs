//! The Prometheus exporter: a counter and a histogram in the text format.

use std::{collections::BTreeMap, fmt::Write, sync::Mutex};

use url::Url;

use crate::api::V1Response;

const BUCKETS: [f64; 4] = [0.0, 10.0, 25.0, 50.0];

#[derive(Default)]
struct Histogram {
    /// How many values were within each limit; `count` stands for `+Inf`.
    buckets: [u64; BUCKETS.len()],
    sum: f64,
    count: u64,
}

#[derive(Default)]
struct Values {
    requests: BTreeMap<(String, &'static str), u64>,
    durations: BTreeMap<String, Histogram>,
}

#[derive(Default)]
pub struct Metrics(Mutex<Values>);

impl Metrics {
    pub fn observe(&self, requested_url: &str, response: &V1Response) {
        let solution = response.solution.as_ref().map_or("", |s| s.url.as_str());
        let url = if solution.is_empty() {
            requested_url
        } else {
            solution
        };
        let domain = domain(url);
        let millis = response.end_timestamp - response.start_timestamp;
        let seconds = millis.max(0) as f64 / 1000.0;

        let mut values = self.0.lock().unwrap();
        let histogram = values.durations.entry(domain.clone()).or_default();
        for (bucket, limit) in histogram.buckets.iter_mut().zip(BUCKETS) {
            *bucket += u64::from(seconds <= limit);
        }
        histogram.sum += seconds;
        histogram.count += 1;
        let key = (domain, result_label(&response.message));
        *values.requests.entry(key).or_default() += 1;
    }

    pub fn render(&self) -> String {
        let values = self.0.lock().unwrap();
        let mut out = String::new();
        if !values.requests.is_empty() {
            out.push_str("# HELP flaresolverr_request Total requests with result\n");
            out.push_str("# TYPE flaresolverr_request counter\n");
        }
        for ((domain, result), count) in &values.requests {
            let domain = escape(domain);
            let _ = writeln!(
                out,
                r#"flaresolverr_request{{domain="{domain}",result="{result}"}} {count}"#
            );
        }
        if !values.durations.is_empty() {
            out.push_str("# HELP flaresolverr_request_duration Request duration in seconds\n");
            out.push_str("# TYPE flaresolverr_request_duration histogram\n");
        }
        for (domain, histogram) in &values.durations {
            let name = "flaresolverr_request_duration";
            let label = format!(r#"domain="{}""#, escape(domain));
            for (limit, count) in BUCKETS.iter().zip(histogram.buckets) {
                let _ = writeln!(out, r#"{name}_bucket{{{label},le="{limit}"}} {count}"#);
            }
            let Histogram { sum, count, .. } = histogram;
            let _ = writeln!(out, r#"{name}_bucket{{{label},le="+Inf"}} {count}"#);
            let _ = writeln!(out, "{name}_sum{{{label}}} {sum}");
            let _ = writeln!(out, "{name}_count{{{label}}} {count}");
        }
        out
    }
}

fn domain(url: &str) -> String {
    let url = Url::parse(url).ok();
    let host = url.as_ref().and_then(Url::host_str).unwrap_or_default();
    let host = host.trim_matches(['[', ']']);
    if host.is_empty() { "unknown" } else { host }.to_string()
}

fn escape(value: &str) -> String {
    let value = value.replace('\\', r"\\").replace('"', "\\\"");
    value.replace('\n', r"\n")
}

pub fn result_label(message: &str) -> &'static str {
    match message {
        "Challenge solved!" => "solved",
        "Challenge not detected!" => "not_detected",
        _ if message.starts_with("Error") => "error",
        _ => "unknown",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::Solution;

    fn response(url: &str, message: &str, millis: i64) -> V1Response {
        V1Response {
            message: message.into(),
            start_timestamp: 1000,
            end_timestamp: 1000 + millis,
            solution: Some(Solution {
                url: url.into(),
                ..Solution::default()
            }),
            ..V1Response::default()
        }
    }

    #[test]
    fn labels() {
        for (message, want) in [
            ("Challenge solved!", "solved"),
            ("Challenge not detected!", "not_detected"),
            (
                "Error: Error solving the challenge. Timeout after 60 seconds.",
                "error",
            ),
            ("", "unknown"),
            ("Session created successfully.", "unknown"),
        ] {
            assert_eq!(result_label(message), want, "{message}");
        }
        for (url, want) in [
            ("https://sub.example.com:8443/x?q=1", "sub.example.com"),
            ("http://127.0.0.1:8191/", "127.0.0.1"),
            ("http://[::1]/", "::1"),
            ("not a url", "unknown"),
            ("", "unknown"),
        ] {
            assert_eq!(domain(url), want, "{url}");
        }
    }

    #[test]
    fn the_text_format() {
        let metrics = Metrics::default();
        assert_eq!(metrics.render(), "");
        metrics.observe(
            "http://asked.test/",
            &response("http://a.test/", "Challenge solved!", 12_500),
        );
        metrics.observe("http://a.test/", &response("", "Error: x", 0));
        assert_eq!(
            metrics.render(),
            r#"# HELP flaresolverr_request Total requests with result
# TYPE flaresolverr_request counter
flaresolverr_request{domain="a.test",result="error"} 1
flaresolverr_request{domain="a.test",result="solved"} 1
# HELP flaresolverr_request_duration Request duration in seconds
# TYPE flaresolverr_request_duration histogram
flaresolverr_request_duration_bucket{domain="a.test",le="0"} 1
flaresolverr_request_duration_bucket{domain="a.test",le="10"} 1
flaresolverr_request_duration_bucket{domain="a.test",le="25"} 2
flaresolverr_request_duration_bucket{domain="a.test",le="50"} 2
flaresolverr_request_duration_bucket{domain="a.test",le="+Inf"} 2
flaresolverr_request_duration_sum{domain="a.test"} 12.5
flaresolverr_request_duration_count{domain="a.test"} 2
"#
        );
    }
}
