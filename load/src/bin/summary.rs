//! Turns the JSON lines from `load --json` into Markdown tables.

use {
    anyhow::{Context, Result, ensure},
    serde_json::Value,
    std::{collections::BTreeMap, fmt::Write},
};

/// The scheduler that others are compared with.
const BASELINE: &str = "builtin";

fn main() -> Result<()> {
    let path = std::env::args().nth(1).context("usage: summary <file>")?;
    let lines = std::fs::read_to_string(&path).with_context(|| path.clone())?;
    let runs = lines
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<Vec<Value>, _>>()?;
    print!("{}", tables(&runs)?);
    Ok(())
}

fn tables(runs: &[Value]) -> Result<String> {
    ensure!(!runs.is_empty(), "no runs");
    let mut shapes: BTreeMap<&str, BTreeMap<&str, Vec<&Value>>> = BTreeMap::new();
    for run in runs {
        let text = |key: &str| {
            run[key]
                .as_str()
                .with_context(|| format!("no {key}: {run}"))
        };
        shapes
            .entry(text("shape")?)
            .or_default()
            .entry(text("label")?)
            .or_default()
            .push(run);
    }

    let mut out = String::new();
    for (shape, schedulers) in &shapes {
        writeln!(out, "### {shape}\n")?;
        writeln!(
            out,
            "| Scheduler | Runs | Earned per block, lamports | Against {BASELINE}, same round | \
             Rounds won | Transactions per block | Cost units per block | \
             Slots waited, typical / slowest 5% |"
        )?;
        writeln!(out, "|---|---|---|---|---|---|---|---|")?;
        let baseline = schedulers.get(BASELINE);
        for (scheduler, runs) in schedulers {
            let (against, won) = match baseline {
                Some(baseline) if *scheduler != BASELINE => against(runs, baseline)?,
                _ => ("-".to_string(), "-".to_string()),
            };
            writeln!(
                out,
                "| {scheduler} | {} | {} | {against} | {won} | {} | {} | {} / {} |",
                runs.len(),
                spread(runs, "earned_per_block")?.show(),
                spread(runs, "transactions_per_block")?.show(),
                spread(runs, "cost_per_block")?.show(),
                spread(runs, "wait_typical")?.middle,
                spread(runs, "wait_slowest")?.middle,
            )?;
        }
        writeln!(out)?;
    }
    writeln!(
        out,
        "Each figure is the middle run, with the lowest and highest in brackets. A round runs \
         every scheduler on the same traffic, one after another, so comparing within a round \
         cancels out slow changes in the machine's speed."
    )?;
    Ok(out)
}

/// The middle change in earnings against the baseline's run in the same round, and how many
/// rounds were won.
fn against(runs: &[&Value], baseline: &[&Value]) -> Result<(String, String)> {
    let number = |run: &Value, key: &str| {
        run[key]
            .as_u64()
            .with_context(|| format!("no {key}: {run}"))
    };
    let mut changes = Vec::new();
    for run in runs {
        let seed = number(run, "seed")?;
        let Some(same_round) = baseline
            .iter()
            .find(|other| other["seed"].as_u64() == Some(seed))
        else {
            continue;
        };
        let earned = number(run, "earned_per_block")? as f64;
        changes.push(earned / number(same_round, "earned_per_block")? as f64 - 1.0);
    }
    if changes.is_empty() {
        return Ok(("-".to_string(), "-".to_string()));
    }
    changes.sort_by(f64::total_cmp);
    let last = changes.len() - 1;
    let middle = (changes[last / 2] + changes[last.div_ceil(2)]) / 2.0;
    let won = changes.iter().filter(|change| **change > 0.0).count();
    Ok((
        format!("{:+.1}%", middle * 100.0),
        format!("{won} of {}", changes.len()),
    ))
}

struct Spread {
    low: u64,
    middle: u64,
    high: u64,
}

impl Spread {
    fn show(&self) -> String {
        let [low, middle, high] = [self.low, self.middle, self.high].map(with_commas);
        format!("{middle} ({low} to {high})")
    }
}

fn spread(runs: &[&Value], key: &str) -> Result<Spread> {
    let mut values = runs
        .iter()
        .map(|run| {
            run[key]
                .as_u64()
                .with_context(|| format!("no {key}: {run}"))
        })
        .collect::<Result<Vec<_>>>()?;
    values.sort_unstable();
    let last = values.len() - 1;
    // Between the two middle runs if there is an even number.
    let middle = (values[last / 2] + values[last.div_ceil(2)]) / 2;
    Ok(Spread {
        low: values[0],
        middle,
        high: values[last],
    })
}

fn with_commas(number: u64) -> String {
    let digits = number.to_string();
    let mut out = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

#[cfg(test)]
mod tests {
    use {super::*, serde_json::json};

    fn run(label: &str, seed: u64, earned: u64) -> Value {
        json!({
            "shape": "hot", "label": label, "seed": seed, "earned_per_block": earned,
            "transactions_per_block": 1, "cost_per_block": 1234567,
            "wait_typical": 1, "wait_slowest": 2,
        })
    }

    #[test]
    fn compares_with_the_baseline_in_the_same_round() {
        let runs = [
            run("builtin", 1, 100),
            run("builtin", 2, 300),
            run("builtin", 3, 200),
            // Less than the middle builtin run, but more than in its own round.
            run("ours", 1, 110),
            run("ours", 2, 270),
            run("ours", 3, 260),
        ];
        let tables = tables(&runs).unwrap();
        assert!(
            tables.contains("| builtin | 3 | 200 (100 to 300) | - | - |"),
            "{tables}"
        );
        assert!(
            tables.contains("| ours | 3 | 260 (110 to 270) | +10.0% | 2 of 3 |"),
            "{tables}"
        );
        assert!(tables.contains("1,234,567"), "{tables}");
    }

    #[test]
    fn missing_numbers_are_an_error() {
        assert!(tables(&[json!({"shape": "hot", "label": "ours"})]).is_err());
        assert!(tables(&[]).is_err());
    }
}
