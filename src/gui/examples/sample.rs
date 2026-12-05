//! Render a text sample to a PPM file: cargo run -p gui --example sample OUT.ppm FONTDIR
use gui::draw::{Image, Text};
use gui::font::Font;
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let (out, dir) = (args.get(1).ok_or("out")?, args.get(2).ok_or("dir")?);
    let mut img = Image::new(760, 220);
    img.fill(0, 0, 760, 220, 0xff1e_2329);
    let mut sans = Text::new(Font::load(&format!("{}/DejaVuSans.ttf", dir))?, 34.0);
    let mut mono = Text::new(Font::load(&format!("{}/DejaVuSansMono.ttf", dir))?, 18.0);
    sans.draw(&mut img, "Asta: Hello, world! 12+30=42", 16.0, 50, 0xffe8_eaed);
    mono.draw(&mut img, "fn main() { println!(\"monospace {}\", 0xff); } // ~`|", 16.0, 100, 0xff98_c379);
    mono.draw(&mut img, "┌──────┐ ░▒▓█ → ← ✓ ✗ ● äöü ß é ñ", 16.0, 140, 0xffe5_c07b);
    let mut small = Text::new(Font::load(&format!("{}/DejaVuSans.ttf", dir))?, 12.0);
    small.draw(&mut img, "Small text at 12 px stays readable: the quick brown fox jumps over the lazy dog.", 16.0, 185, 0xff9a_a3ad);
    let mut data = format!("P6\n{} {}\n255\n", img.w, img.h).into_bytes();
    for p in &img.px {
        let [b, g, r, _] = p.to_le_bytes();
        data.extend_from_slice(&[r, g, b]);
    }
    std::fs::write(out, data)?;
    Ok(())
}
