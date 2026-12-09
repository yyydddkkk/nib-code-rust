fn main() -> anyhow::Result<()> {
    let smoke = std::env::args().any(|a| a == "--smoke");
    nib::sandbox::benchmark::run(
        std::io::stdout().lock(),
        if smoke { 1 } else { 10 },
        if smoke { 0 } else { 2 },
        smoke,
    )
}
