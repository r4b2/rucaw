//! `mixer` lists sessions; `mixer <process_name> <volume>` sets a process volume (0.0-1.0).
#[cfg(windows)]
fn main() -> rucaw::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [] => {
            for s in rucaw::list_sessions(&rucaw::ListSessionsOptions::default())? {
                println!(
                    "{:>6}  {:<30} {:>5.2}  {:?}",
                    s.pid, s.process_name, s.volume, s.state
                );
            }
        }
        [name, vol] => {
            let vol: f32 = vol.parse().map_err(|_| {
                rucaw::Error::InvalidArgument(format!("volume must be a number: {vol}"))
            })?;
            println!(
                "{} session(s) updated",
                rucaw::set_process_volume(name, vol)?
            );
        }
        _ => {
            eprintln!("usage: mixer [<process_name> <volume>]");
            std::process::exit(2);
        }
    }
    Ok(())
}

#[cfg(not(windows))]
fn main() {
    println!("rucaw is Windows-only");
}
