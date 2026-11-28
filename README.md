# rucaw

Pure-Rust Windows Core Audio: per-app sessions, devices, endpoint volume, default-device switching and change notifications. Split out of the `jscaw` napi addon.

Windows only. On other targets the crate compiles to an empty crate.

```rust
use rucaw::{list_sessions, set_process_volume, ListSessionsOptions};

fn main() -> rucaw::Result<()> {
    for s in list_sessions(&ListSessionsOptions::default())? {
        println!("{} (pid {}): {:.0}%", s.process_name, s.pid, s.volume * 100.0);
    }
    let n = set_process_volume("spotify.exe", 0.5)?;
    println!("{n} session(s) updated");
    Ok(())
}
```

See `examples/mixer.rs`: `cargo run --example mixer [<process_name> <volume>]`.

## Threading

- COM is initialised per calling thread as needed.
- Event callbacks (`on_*`) run on a COM notification thread, not yours.
- Never drop a `Subscription` from inside its own callback.
- Subscribe from an MTA / non-STA thread.

## License

MIT
