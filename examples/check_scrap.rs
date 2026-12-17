use scrap::{Capturer, Display};
use std::{io::ErrorKind::WouldBlock, thread, time::Duration};

fn main() {
    let d = Display::primary().expect("No primary display");
    let mut c = Capturer::new(d).expect("Capturer failed");
    let (w, h) = (c.width(), c.height());
    loop {
        match c.frame() {
            Ok(buf) => {
                let non_black = buf.chunks_exact(4).filter(|p| p[0] > 0 || p[1] > 0 || p[2] > 0).count();
                let total = w * h;
                println!("Размер: {}x{} | Нечёрных пикселей: {} из {} ({:.1}%)", w, h, non_black, total, non_black as f64 * 100.0 / total as f64);
                break;
            }
            Err(e) if e.kind() == WouldBlock => thread::sleep(Duration::from_millis(10)),
            Err(e) => panic!("Ошибка: {e}"),
        }
    }
}
