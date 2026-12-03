//! Manual test: `cargo run -p flydigi --example dock -- info` or `-- color ff8800`

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut dock = flydigi::Dock::open_first()?;
    match args.first().map(String::as_str) {
        Some("color") => {
            let hex = args.get(1).ok_or("color <rrggbb>")?.trim_start_matches('#');
            let v = u32::from_str_radix(hex, 16)?;
            let rgb = [(v >> 16) as u8, (v >> 8) as u8, v as u8];
            let t = std::time::Instant::now();
            let packs = dock.set_static(rgb)?;
            println!("{packs} packs in {:?}", t.elapsed());
        }
        _ => {
            let info = dock.info()?;
            println!("{}: {info:?}", dock.path().display());
            println!("{:?}", dock.led_header()?);
        }
    }
    Ok(())
}
