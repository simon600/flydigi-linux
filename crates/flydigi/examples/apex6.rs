//! Manual test: `cargo run -p flydigi --example apex6 -- info`,
//! `-- color 8aadf4 [brightness 0-100]` or `-- off`

use flydigi::apex6::{Apex6, Lighting};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut pad = Apex6::open_first()?;
    let lighting = match args.first().map(String::as_str) {
        Some("color") => {
            let hex = args.get(1).ok_or("color <rrggbb> [brightness]")?.trim_start_matches('#');
            let v = u32::from_str_radix(hex, 16)?;
            let brightness = args.get(2).map(|b| b.parse()).transpose()?.unwrap_or(100);
            Some(Lighting::Solid([(v >> 16) as u8, (v >> 8) as u8, v as u8], brightness))
        }
        Some("off") => Some(Lighting::Off),
        _ => None,
    };
    let info = pad.info()?;
    println!("{}: {} {info:?}", pad.path().display(), info.model());
    println!("lighting before: {:?}", pad.lighting_info()?);
    if let Some(lighting) = lighting {
        let t = std::time::Instant::now();
        let wrote = pad.set_lighting(lighting)?;
        println!("{lighting:?}: {} in {:?}", if wrote { "written" } else { "already set" }, t.elapsed());
        println!("lighting after:  {:?}", pad.lighting_info()?);
    }
    Ok(())
}
