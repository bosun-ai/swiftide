use std::{env, process::Command};

use anyhow::{Result, bail, ensure};
use indexing_benchmarks::{CASES, Case, Fixture};
use serde_json::{Value, json};

#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

fn main() -> Result<()> {
    let mut args = env::args().skip(1);
    let mut scenario = None;
    let mut profile = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--scenario" => {
                scenario = Some(
                    args.next()
                        .ok_or_else(|| anyhow::anyhow!("missing scenario"))?,
                );
            }
            "--profile" => profile = true,
            _ => bail!("unexpected argument {arg}"),
        }
    }
    let mut results = json!({});
    if let Some(name) = scenario {
        let &(_, case) = CASES
            .iter()
            .find(|(id, _)| *id == name)
            .ok_or_else(|| anyhow::anyhow!("unknown scenario {name}"))?;
        ensure!(!matches!(case, Case::Index(4)), "parallel timing only");
        let fixture = Fixture::new(case)?;
        let nodes = fixture.inputs();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let builder = dhat::Profiler::builder();
        let profiler = if profile {
            builder.file_name(format!("dhat-{name}.json")).build()
        } else {
            builder.testing().trim_backtraces(Some(4)).build()
        };
        runtime.block_on(fixture.run(nodes))?;
        let stats = dhat::HeapStats::get();
        drop(profiler);
        results[name] = json!({"allocations":stats.total_blocks,"bytes":stats.total_bytes,"peak":stats.max_bytes});
    } else {
        ensure!(!profile, "select a scenario to profile");
        for &(name, case) in CASES {
            if matches!(case, Case::Index(4)) {
                continue;
            }
            let output = Command::new(env::current_exe()?)
                .args(["--scenario", name])
                .output()?;
            ensure!(
                output.status.success(),
                "{name}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let mut row: Value = serde_json::from_slice(&output.stdout)?;
            results[name] = row[name].take();
        }
    }
    println!("{results:#}");
    Ok(())
}
