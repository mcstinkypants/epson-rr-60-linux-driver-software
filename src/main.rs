//! RR-60 Scan: a Linux driver and scanning app for the Epson RR-60.
//!
//! Without arguments it opens the scanning window. Command-line use:
//!   rr60-scan --list                     list Epson USB devices
//!   rr60-scan --info [--test]            show what the scanner reports
//!   rr60-scan --scan out.pdf [--dpi 300] [--mode color|gray|bw]
//!             [--size auto|letter|a4|a5|card] [--duplex] [--raw] [--test]
//!   rr60-scan --screenshot shot.png      open the window, save a picture of it, quit

mod app;
mod driver;
mod esci2;
mod output;
mod sim;
mod usb;

use driver::{ColorMode, PaperSize, ScanEvent, ScanSettings, Scanner, Transport};
use eframe::egui;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

fn arg_value(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1).cloned())
}

fn open_transport(test: bool) -> Result<Box<dyn Transport>, String> {
    if test {
        return Ok(Box::new(sim::SimTransport::new(2)));
    }
    let devs = usb::find_devices();
    let dev = devs
        .iter()
        .find(|d| d.is_rr60)
        .or(devs.first())
        .ok_or("no Epson RR-60 found on USB (is it plugged in and switched on?)")?;
    Ok(Box::new(usb::UsbTransport::open(dev)?))
}

fn cli(args: &[String]) -> Result<(), String> {
    let test = args.iter().any(|a| a == "--test");
    if args.iter().any(|a| a == "--list") {
        let devs = usb::find_devices();
        if devs.is_empty() {
            println!("No Epson USB devices found.");
        }
        for d in devs {
            println!("{}{}", d.label(), if d.is_rr60 { "  <- RR-60" } else { "" });
        }
        return Ok(());
    }
    let mut sc = Scanner::new(open_transport(test)?);
    sc.open()?;
    if args.iter().any(|a| a == "--info") {
        let i = &sc.info;
        println!("Product:      {}", i.product);
        println!("Serial:       {}", i.serial);
        println!("Firmware:     {}", i.firmware);
        println!("Both sides:   {}", i.has_duplex);
        println!("Max area:     {:.2} x {:.2} in", i.max_width_in, i.max_height_in);
        println!("Paper guide:  {}", i.alignment);
        println!("Resolutions:  {:?}", i.resolutions);
        println!("INFO tokens:  {:?}", i.info.0);
        println!("CAPA tokens:  {:?}", i.caps.0);
        return Ok(());
    }
    let out = PathBuf::from(arg_value(args, "--scan").ok_or("--scan needs a file name")?);
    let mut s = ScanSettings::default();
    if let Some(d) = arg_value(args, "--dpi") {
        s.dpi = d.parse().map_err(|_| "bad --dpi")?;
    }
    s.color = match arg_value(args, "--mode").as_deref() {
        Some("gray") | Some("grey") => ColorMode::Gray,
        Some("bw") | Some("mono") => ColorMode::BlackWhite,
        _ => ColorMode::Color,
    };
    s.paper = match arg_value(args, "--size").as_deref() {
        Some("letter") => PaperSize::Letter,
        Some("a4") => PaperSize::A4,
        Some("a5") => PaperSize::A5,
        Some("card") => PaperSize::BusinessCard,
        _ => PaperSize::Auto,
    };
    s.duplex = args.iter().any(|a| a == "--duplex");
    s.jpeg_transfer = !args.iter().any(|a| a == "--raw");
    let cancel = Arc::new(AtomicBool::new(false));
    let mut pages = vec![];
    let mut err = None;
    sc.scan(&s, &cancel, &mut |e| match e {
        ScanEvent::Status(m) => eprintln!("{m}"),
        ScanEvent::Page(p) => match output::decode(&p) {
            Ok(p) => pages.push(p),
            Err(e) => err = Some(e),
        },
    })?;
    if let Some(e) = err {
        return Err(e);
    }
    let kind = match out.extension().and_then(|e| e.to_str()).map(|e| e.to_lowercase()).as_deref() {
        Some("jpg") | Some("jpeg") => output::FileType::Jpeg,
        Some("png") => output::FileType::Png,
        Some("tif") | Some("tiff") => output::FileType::Tiff,
        _ => output::FileType::Pdf,
    };
    let imgs: Vec<_> = pages.iter().map(|p| p.image.clone()).collect();
    let dpis: Vec<_> = pages.iter().map(|p| p.dpi).collect();
    let folder = out.parent().filter(|p| !p.as_os_str().is_empty()).map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    let base = out.file_stem().and_then(|s| s.to_str()).unwrap_or("scan");
    for f in output::save(&imgs, &dpis, kind, &folder, base, 90)? {
        println!("{}", f.display());
    }
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{}", include_str!("../README.md"));
        return;
    }
    if args.iter().any(|a| a == "--list" || a == "--info" || a == "--scan") {
        if let Err(e) = cli(&args) {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
        return;
    }

    let screenshot = arg_value(&args, "--screenshot").map(PathBuf::from);
    let start_test = args.iter().any(|a| a == "--test");
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("RR-60 Scan")
        .with_app_id("rr60-scan")
        .with_inner_size([1180.0, 780.0])
        .with_min_inner_size([900.0, 600.0]);
    if screenshot.is_some() {
        viewport = viewport.with_active(false);
        #[cfg(target_os = "windows")]
        {
            viewport = viewport.with_window_level(egui::WindowLevel::AlwaysOnBottom);
        }
    }
    let options = eframe::NativeOptions { viewport, ..Default::default() };
    let shot = screenshot.clone();
    if let Err(e) = eframe::run_native(
        "RR-60 Scan",
        options,
        Box::new(move |cc| Ok(Box::new(app::ScanApp::new(cc, shot, start_test)))),
    ) {
        eprintln!("could not open the window: {e}");
        std::process::exit(1);
    }
}
