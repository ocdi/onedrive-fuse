use crate::profiles::Status;
use gtk::cairo::{Context, Format, ImageSurface, LineCap, LineJoin, LinearGradient};
use ksni::Icon;
use std::f64::consts::TAU;

// Draw at panel resolution to keep the outline and status mark crisp. A
// separate shape for each state keeps the badge legible without colour.
pub fn cloud(status: Status, size: i32) -> Icon {
    let mut surface = ImageSurface::create(Format::ARgb32, size, size).unwrap();
    let cr = Context::new(&surface).unwrap();
    cr.scale(f64::from(size) / 32.0, f64::from(size) / 32.0);
    cr.set_line_cap(LineCap::Round);
    cr.set_line_join(LineJoin::Round);
    cr.move_to(8.0, 25.0);
    cr.curve_to(-0.5, 25.0, -1.0, 13.5, 6.2, 12.0);
    cr.curve_to(7.5, 0.7, 23.4, 0.1, 25.4, 12.4);
    cr.curve_to(33.2, 13.8, 32.0, 25.0, 24.5, 25.0);
    cr.close_path();
    let sky = LinearGradient::new(10.0, 4.0, 18.0, 25.0);
    sky.add_color_stop_rgb(0.0, 0.31, 0.84, 1.0);
    sky.add_color_stop_rgb(1.0, 0.05, 0.39, 0.91);
    cr.set_source(&sky).unwrap();
    cr.fill_preserve().unwrap();
    cr.set_line_width(1.1);
    cr.set_source_rgba(1.0, 1.0, 1.0, 0.85);
    cr.stroke().unwrap();
    cr.arc(23.5, 22.5, 7.6, 0.0, TAU);
    let (r, g, b) = match status {
        Status::Stopped => (0.32, 0.38, 0.46),
        Status::Idle => (0.02, 0.61, 0.35),
        Status::Busy => (0.11, 0.29, 0.76),
        Status::Waiting => (0.88, 0.49, 0.02),
        Status::Error => (0.87, 0.14, 0.21),
    };
    cr.set_source_rgb(r, g, b);
    cr.fill_preserve().unwrap();
    cr.set_source_rgb(1.0, 1.0, 1.0);
    cr.set_line_width(1.3);
    cr.stroke().unwrap();
    cr.set_line_width(2.2);
    match status {
        Status::Stopped => {
            cr.move_to(20.0, 22.5);
            cr.line_to(27.0, 22.5);
        }
        Status::Idle => {
            cr.move_to(19.8, 22.5);
            cr.line_to(22.4, 25.0);
            cr.line_to(27.2, 19.9);
        }
        Status::Busy => {
            cr.move_to(23.5, 26.0);
            cr.line_to(23.5, 19.0);
            cr.move_to(20.5, 22.0);
            cr.line_to(23.5, 19.0);
            cr.line_to(26.5, 22.0);
        }
        Status::Waiting => {
            for x in [21.5, 25.5] {
                cr.move_to(x, 20.0);
                cr.line_to(x, 25.0);
            }
        }
        Status::Error => {
            cr.move_to(23.5, 18.8);
            cr.line_to(23.5, 23.0);
            cr.move_to(23.5, 26.1);
            cr.line_to(23.5, 26.2);
        }
    }
    cr.stroke().unwrap();
    drop(cr);
    let mut data = surface.data().unwrap().to_vec();
    // Cairo uses native-endian premultiplied pixels. SNI wants straight ARGB.
    for pixel in data.chunks_exact_mut(4) {
        let argb = u32::from_ne_bytes((*pixel).try_into().unwrap()).to_be_bytes();
        let alpha = u16::from(argb[0]);
        pixel.copy_from_slice(&argb);
        for channel in &mut pixel[1..] {
            *channel = (u16::from(*channel) * 255 + alpha / 2)
                .checked_div(alpha)
                .unwrap_or_default() as u8;
        }
    }
    Icon {
        width: size,
        height: size,
        data,
    }
}
