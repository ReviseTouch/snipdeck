//! Text recognition: Windows.Media.Ocr on Windows, the Vision framework on
//! macOS, the user's own `tesseract` on Linux.
//!
//! The Windows side uses the OS's built-in OCR engine (introduced in Windows 8.1, still
//! present and improved on Win11). No external dependency, no model
//! download. Language picked from the user's profile; falls back to
//! en-US if the profile has no OCR-supported language installed.
//!
//! The work is dispatched to a fresh thread initialised as MTA so we
//! don't risk dead-locking on the Slint event loop (which runs the
//! main thread in STA). WinRT async ops also poll the calling thread's
//! message queue from `.get()` — without a clean apartment that can
//! produce hard-to-diagnose access violations, which is what the
//! initial naive implementation hit.
//!
//! Reference implementation studied: the Descolada/AHK OCR class
//! shipped with the legacy Snipper-AHK project. It pre-scales tiny
//! images (<40 px on either axis) before handing them to the engine
//! — we do the same.

#[cfg(target_os = "windows")]
pub fn extract_text(image: &image::RgbaImage) -> anyhow::Result<String> {
    use std::sync::mpsc;

    // WinRT OCR fails on very small images (~< 40 px) — Microsoft
    // doesn't document the exact threshold, but the AHK reference
    // hits errors at <40 and resolves it by up-scaling. We do the
    // same with a Lanczos filter so the result looks reasonable.
    let working = upscale_if_tiny(image);
    let img = working.as_ref().unwrap_or(image);

    // Encode as PNG into memory. PNG decode → SoftwareBitmap path is
    // robust to row-pitch / colour-order differences across GPUs.
    let mut png_bytes: Vec<u8> = Vec::new();
    {
        use anyhow::Context;
        let mut cursor = std::io::Cursor::new(&mut png_bytes);
        image::write_buffer_with_format(
            &mut cursor,
            img.as_raw(),
            img.width(),
            img.height(),
            image::ExtendedColorType::Rgba8,
            image::ImageFormat::Png,
        )
        .context("encoding snip as PNG for OCR")?;
    }

    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        // Wrap in catch_unwind so a panic inside windows-rs surfaces
        // as a normal error rather than aborting the whole process.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            ocr_winrt_blocking(&png_bytes)
        }));
        let send = match result {
            Ok(r) => r,
            Err(_) => Err(anyhow::anyhow!("internal error during OCR")),
        };
        let _ = tx.send(send);
    });
    rx.recv()
        .map_err(|_| anyhow::anyhow!("OCR thread did not respond"))?
}

#[cfg(target_os = "windows")]
pub fn engine_name() -> &'static str {
    "windows-media-ocr"
}

#[cfg(target_os = "macos")]
pub fn engine_name() -> &'static str {
    "macos-vision"
}

#[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
pub fn engine_name() -> &'static str {
    "tesseract"
}

fn upscale_if_tiny(image: &image::RgbaImage) -> Option<image::RgbaImage> {
    let (w, h) = (image.width(), image.height());
    let min = w.min(h);
    if min >= 40 {
        return None;
    }
    let scale = 40.0_f32 / min as f32;
    let nw = ((w as f32) * scale).ceil() as u32;
    let nh = ((h as f32) * scale).ceil() as u32;
    Some(image::imageops::resize(
        image,
        nw,
        nh,
        image::imageops::FilterType::Lanczos3,
    ))
}

#[cfg(target_os = "windows")]
fn ocr_winrt_blocking(png_bytes: &[u8]) -> anyhow::Result<String> {
    use anyhow::{anyhow, Context};
    use windows::core::HSTRING;
    use windows::Globalization::Language;
    use windows::Graphics::Imaging::BitmapDecoder;
    use windows::Media::Ocr::OcrEngine;
    use windows::Storage::Streams::{DataWriter, InMemoryRandomAccessStream};
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

    // Initialise this worker thread's apartment as MTA. RoInitialize
    // would also work but CoInitializeEx is interchangeable for our
    // purposes and the windows-rs feature set already includes Com.
    // Failure (e.g. already-initialised, or a different mode) is fine
    // — we only need *some* apartment, not specifically MTA.
    let com_initialised = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();

    let result = (|| -> anyhow::Result<String> {
        let stream = InMemoryRandomAccessStream::new().context("creating WinRT stream")?;
        let writer = DataWriter::CreateDataWriter(&stream).context("creating DataWriter")?;
        writer.WriteBytes(png_bytes).context("writing PNG bytes")?;
        writer
            .StoreAsync()
            .context("StoreAsync")?
            .get()
            .context("StoreAsync.get")?;
        writer
            .FlushAsync()
            .context("FlushAsync")?
            .get()
            .context("FlushAsync.get")?;
        let _ = writer.DetachStream();
        stream.Seek(0).context("seek stream")?;

        let decoder = BitmapDecoder::CreateAsync(&stream)
            .context("BitmapDecoder::CreateAsync")?
            .get()
            .context("BitmapDecoder::CreateAsync.get")?;
        let software_bitmap = decoder
            .GetSoftwareBitmapAsync()
            .context("GetSoftwareBitmapAsync")?
            .get()
            .context("GetSoftwareBitmapAsync.get")?;

        // Try the user's profile languages first (so installed TR/EN
        // packs are picked automatically); fall back to en-US.
        let engine = match OcrEngine::TryCreateFromUserProfileLanguages() {
            Ok(e) => e,
            Err(_) => {
                let lang = Language::CreateLanguage(&HSTRING::from("en-US"))
                    .context("creating fallback Language")?;
                OcrEngine::TryCreateFromLanguage(&lang).context("TryCreateFromLanguage(en-US)")?
            }
        };

        let result = engine
            .RecognizeAsync(&software_bitmap)
            .context("RecognizeAsync")?
            .get()
            .context("RecognizeAsync.get")?;
        let text = result.Text().context("OcrResult::Text")?;
        let text = text.to_string_lossy();
        if text.trim().is_empty() {
            return Err(anyhow!("OCR returned empty — no text found in the image"));
        }
        Ok(text)
    })();

    if com_initialised {
        unsafe { CoUninitialize() };
    }
    result
}

/// The argument that makes this program read one picture and quit: see
/// [`extract_text`].
#[cfg(target_os = "macos")]
const HELPER_ARG: &str = "--read-text";

/// macOS backend: the Vision framework's text recogniser, the one behind Live
/// Text. Part of the system, on the machine itself: nothing to install, nothing
/// sent anywhere. Blocks while it reads, so callers run it off the UI thread,
/// as they do the others.
///
/// It runs in a process of its own, this program started again with
/// [`HELPER_ARG`]. macOS compiles the models for the machine, about a minute's
/// work, and throws the result away again after some hours. A process that had
/// used them before that got an error for every picture from then on, while a
/// new one simply had them compiled again: a Snipdeck left open since the
/// morning stopped reading text until it was restarted. The models' memory
/// goes with the helper too.
#[cfg(target_os = "macos")]
pub fn extract_text(image: &image::RgbaImage) -> anyhow::Result<String> {
    use anyhow::Context;

    let working = upscale_if_tiny(image);
    let image = working.as_ref().unwrap_or(image);
    let mut png = Vec::new();
    image
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .context("encoding the snip for text recognition")?;
    let text = helper::read(&png)?;
    if text.trim().is_empty() {
        anyhow::bail!("OCR returned empty — no text found in the image");
    }
    Ok(text)
}

/// Have macOS compile its text-recognition models now, in the background, if
/// it has to: 40 to 80 seconds on an M6, against a quarter of a second once
/// they are there. Left to the first snip, "copy text" sat there for a minute
/// as if it had hung.
#[cfg(target_os = "macos")]
pub fn warm_up() {
    let spawned = std::thread::Builder::new().name("ocr-warm-up".into()).spawn(|| {
        let started = std::time::Instant::now();
        match helper::read(include_bytes!("../assets/ocr_warmup.png")) {
            Ok(_) => {
                log::info!("text recognition ready after {:.1} s", started.elapsed().as_secs_f32())
            }
            Err(e) => log::warn!("text recognition is not available: {e:#}"),
        }
    });
    if let Err(e) = spawned {
        log::warn!("could not start the text recognition warm-up: {e}");
    }
}

/// The helper's side: a PNG on stdin, its text on stdout. `None` when this
/// process was not started as one, its exit code when it was. `main` asks
/// before it does anything else.
#[cfg(target_os = "macos")]
pub fn run_as_helper() -> Option<i32> {
    use std::io::{Read, Write};
    if std::env::args().nth(1).as_deref() != Some(HELPER_ARG) {
        return None;
    }
    let mut png = Vec::new();
    let done = std::io::stdin()
        .read_to_end(&mut png)
        .map_err(anyhow::Error::from)
        .and_then(|_| objc2::rc::autoreleasepool(|_| vision::recognise(&png)))
        .and_then(|text| Ok(std::io::stdout().write_all(text.as_bytes())?));
    Some(match done {
        Ok(()) => 0,
        Err(e) => {
            eprint!("{e:#}");
            1
        }
    })
}

/// Running the helper: one at a time, tried again when macOS turns it away.
#[cfg(target_os = "macos")]
mod helper {
    use std::io::{Read, Write};
    use std::process::{Command, Stdio};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    use anyhow::{anyhow, bail, Context, Result};

    /// While the models are being compiled for one process macOS refuses the
    /// next within seconds rather than have it wait. Our own never compete
    /// with each other for it this way; other programs still can.
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

    /// The waits between tries. Together with the tries themselves they outlast
    /// a compilation another program has under way.
    const PAUSES: [Duration; 3] =
        [Duration::from_secs(5), Duration::from_secs(20), Duration::from_secs(45)];

    /// Compiling took 80 s at the worst; past this a helper is stuck, and
    /// every picture after it would wait on the lock for good.
    const LIMIT: Duration = Duration::from_secs(180);

    pub(super) fn read(png: &[u8]) -> Result<String> {
        let exe = std::env::current_exe().context("finding our own executable")?;
        let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        with_retries(&PAUSES, || {
            let mut command = Command::new(&exe);
            command.arg(super::HELPER_ARG);
            run(command, png, LIMIT)
        })
    }

    pub(super) fn with_retries(
        pauses: &[Duration],
        mut attempt: impl FnMut() -> Result<String>,
    ) -> Result<String> {
        for pause in pauses {
            match attempt() {
                Ok(text) => return Ok(text),
                Err(e) => log::info!("{e:#}; trying again in {} s", pause.as_secs()),
            }
            std::thread::sleep(*pause);
        }
        attempt()
    }

    /// `command`'s output for `input`, or why there is none. Killed at `limit`.
    pub(super) fn run(mut command: Command, input: &[u8], limit: Duration) -> Result<String> {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("starting the text recognition helper")?;
        let mut stdin = child.stdin.take().context("helper stdin")?;
        let mut stdout = child.stdout.take().context("helper stdout")?;
        let mut stderr = child.stderr.take().context("helper stderr")?;
        // Every pipe on a thread of its own: a full one that nobody empties
        // stops the helper, and this side with it.
        std::thread::scope(|s| {
            s.spawn(move || {
                let _ = stdin.write_all(input); // closed on return: the end of the picture
            });
            let out = s.spawn(move || {
                let mut text = Vec::new();
                stdout.read_to_end(&mut text).map(|_| text)
            });
            let err = s.spawn(move || {
                let mut text = String::new();
                let _ = stderr.read_to_string(&mut text);
                text
            });
            let started = Instant::now();
            let status = loop {
                if let Some(status) = child.try_wait().context("waiting for the helper")? {
                    break status;
                }
                if started.elapsed() > limit {
                    let _ = child.kill();
                    let _ = child.wait();
                    bail!("text recognition did not answer in {} s", limit.as_secs());
                }
                std::thread::sleep(Duration::from_millis(10));
            };
            let out = out.join().map_err(|_| anyhow!("reading the helper's answer"))??;
            let err = err.join().unwrap_or_default();
            if !status.success() {
                bail!("text recognition failed ({status}): {}", err.trim());
            }
            String::from_utf8(out).context("the helper's answer is not text")
        })
    }
}

#[cfg(target_os = "macos")]
mod vision {
    use anyhow::{anyhow, Result};
    use objc2::rc::{Allocated, Retained};
    use objc2::runtime::AnyObject;
    use objc2::{class, msg_send, sel};
    use objc2_foundation::{NSArray, NSData, NSDictionary, NSError, NSLocale, NSString};

    // Loads the framework; its classes are then found by name.
    #[link(name = "Vision", kind = "framework")]
    unsafe extern "C" {}

    /// VNRequestTextRecognitionLevelAccurate. The fast level reads no Turkish
    /// and takes interface text for the wrong letters.
    const ACCURATE: isize = 0;

    /// The lines of text in a PNG, top to bottom as Vision orders them.
    pub(super) fn recognise(png: &[u8]) -> Result<String> {
        let failed = |e: Retained<NSError>| anyhow!("text recognition failed: {}", e.localizedDescription());
        // SAFETY: Vision's documented selectors, with their documented argument
        // and return types; the two that macOS 11 lacks are asked for first.
        unsafe {
            let request: Retained<AnyObject> = msg_send![class!(VNRecognizeTextRequest), new];
            let _: () = msg_send![&request, setRecognitionLevel: ACCURATE];
            let _: () = msg_send![&request, setUsesLanguageCorrection: true];
            if responds(&request, sel!(supportedRecognitionLanguagesAndReturnError:)) {
                let supported: Result<Retained<NSArray<NSString>>, Retained<NSError>> =
                    msg_send![&request, supportedRecognitionLanguagesAndReturnError: _];
                let supported = supported.map_err(failed)?;
                let wanted = languages(
                    &strings(&NSLocale::preferredLanguages()),
                    &strings(&supported),
                );
                let wanted: Vec<_> = wanted.iter().map(|l| NSString::from_str(l)).collect();
                let wanted = NSArray::from_retained_slice(&wanted);
                let _: () = msg_send![&request, setRecognitionLanguages: &*wanted];
            }
            // The list above is what the user reads; a snip can be in anything.
            if responds(&request, sel!(setAutomaticallyDetectsLanguage:)) {
                let _: () = msg_send![&request, setAutomaticallyDetectsLanguage: true];
            }

            let data = NSData::with_bytes(png);
            let options = NSDictionary::<NSString, AnyObject>::new();
            let handler: Allocated<AnyObject> = msg_send![class!(VNImageRequestHandler), alloc];
            let handler: Retained<AnyObject> =
                msg_send![handler, initWithData: &*data, options: &*options];
            let requests = NSArray::from_retained_slice(std::slice::from_ref(&request));
            let done: Result<(), Retained<NSError>> =
                msg_send![&handler, performRequests: &*requests, error: _];
            done.map_err(failed)?;

            let found: Option<Retained<NSArray<AnyObject>>> = msg_send![&request, results];
            let mut lines = Vec::new();
            for line in found.iter().flat_map(|f| f.iter()) {
                let best: Retained<NSArray<AnyObject>> = msg_send![&line, topCandidates: 1usize];
                if let Some(best) = best.firstObject() {
                    let text: Retained<NSString> = msg_send![&best, string];
                    lines.push(text.to_string());
                }
            }
            Ok(lines.join("\n"))
        }
    }

    unsafe fn responds(object: &AnyObject, selector: objc2::runtime::Sel) -> bool {
        // SAFETY: every NSObject answers `respondsToSelector:`.
        unsafe { msg_send![object, respondsToSelector: selector] }
    }

    fn strings(list: &NSArray<NSString>) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    /// The user's own languages, in their order, as Vision names them, and
    /// English last: Vision gives the earlier ones more weight, and interface
    /// text is often English whatever the user speaks. A language it has under
    /// another region ("tr-DE" for a Turk in Germany) is taken there.
    pub(super) fn languages(preferred: &[String], supported: &[String]) -> Vec<String> {
        let primary = |tag: &str| tag.split('-').next().unwrap_or(tag).to_ascii_lowercase();
        let mut out: Vec<String> = Vec::new();
        for tag in preferred.iter().map(String::as_str).chain(["en-US"]) {
            let hit = supported
                .iter()
                .find(|s| s.eq_ignore_ascii_case(tag))
                // "zh-Hans-CN" is Vision's "zh-Hans"; the primary subtag alone
                // would settle for whichever Chinese came first.
                .or_else(|| {
                    supported
                        .iter()
                        .filter(|s| tag.starts_with(s.as_str()))
                        .max_by_key(|s| s.len())
                })
                .or_else(|| supported.iter().find(|s| primary(s) == primary(tag)));
            if let Some(hit) = hit {
                if !out.contains(hit) {
                    out.push(hit.clone());
                }
            }
        }
        out
    }
}

/// Linux backend: shell out to the user's own `tesseract` if it is
/// installed (runtime detection — no bundled binaries, no downloads; the
/// distro package is the trusted install path). Absent tesseract, OCR
/// degrades gracefully: callers already treat an Err as "skip indexing".
#[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
pub fn extract_text(image: &image::RgbaImage) -> anyhow::Result<String> {
    use anyhow::Context;
    use std::process::Command;

    // Which language packs are installed? Prefer Turkish+English when
    // present; otherwise let tesseract use its default (eng).
    let langs = Command::new("tesseract")
        .arg("--list-langs")
        .output()
        .context(
            "tesseract not found — install it for OCR (e.g. `sudo apt install tesseract-ocr tesseract-ocr-tur`)",
        )?;
    let installed = String::from_utf8_lossy(&langs.stdout);
    let mut wanted: Vec<&str> = Vec::new();
    for lang in ["tur", "eng"] {
        if installed.lines().any(|l| l.trim() == lang) {
            wanted.push(lang);
        }
    }

    // A snip of one line of interface text is often 20 px tall, and tesseract
    // reads text that small poorly; the Windows path above scales such images
    // up before OCR, and this one now does too.
    let working = upscale_if_tiny(image);
    let image = working.as_ref().unwrap_or(image);

    // The image goes in on stdin, never through a file. A temp PNG in /tmp was
    // readable by every local user (0644) for as long as tesseract ran — the
    // full snip, on the "clipboard only" path too. `stdin` as the input name
    // has been tesseract's way to read a pipe since 4.0.
    let mut png = Vec::new();
    image
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .context("encoding the snip for tesseract")?;
    let mut cmd = Command::new("tesseract");
    cmd.arg("stdin").arg("stdout");
    if !wanted.is_empty() {
        cmd.arg("-l").arg(wanted.join("+"));
    }
    let mut child = cmd
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .context("running tesseract")?;
    // Feed it from a thread: tesseract may start writing before it has read
    // everything, and a full stdout pipe against a full stdin pipe deadlocks.
    let mut stdin = child.stdin.take().context("tesseract stdin")?;
    let feeder = std::thread::spawn(move || std::io::Write::write_all(&mut stdin, &png));
    let out = child.wait_with_output().context("running tesseract")?;
    let _ = feeder.join();

    if !out.status.success() {
        anyhow::bail!(
            "tesseract failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if text.is_empty() {
        anyhow::bail!("OCR returned empty — no text found in the image");
    }
    Ok(text)
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use std::process::Command;
    use std::time::Duration;

    use super::*;

    fn owned(tags: &[&str]) -> Vec<String> {
        tags.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn the_users_languages_come_first_and_english_last() {
        let supported = owned(&["en-US", "fr-FR", "zh-Hant", "zh-Hans", "tr-TR"]);
        let pick = |preferred: &[&str]| vision::languages(&owned(preferred), &supported);
        assert_eq!(pick(&["tr-TR"]), ["tr-TR", "en-US"]);
        assert_eq!(pick(&["tr-DE", "en-GB"]), ["tr-TR", "en-US"]);
        assert_eq!(pick(&["zh-Hans-CN"]), ["zh-Hans", "en-US"]);
        assert_eq!(pick(&["cy-GB"]), ["en-US"]);
    }

    /// A stand-in for the helper: what goes in must come out whole, more of it
    /// than a pipe holds.
    #[test]
    fn a_large_picture_passes_through_the_pipes() {
        let input = "satır\n".repeat(200_000);
        let out = helper::run(Command::new("/bin/cat"), input.as_bytes(), Duration::from_secs(20));
        assert_eq!(out.expect("cat copies its input"), input);
    }

    #[test]
    fn a_failing_helper_says_why() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "cat >/dev/null; echo refused >&2; exit 1"]);
        let e = helper::run(command, b"png", Duration::from_secs(20)).unwrap_err();
        assert!(e.to_string().contains("refused"), "{e}");
    }

    #[test]
    fn a_stuck_helper_is_stopped() {
        let mut command = Command::new("/bin/sleep");
        command.arg("60");
        let started = std::time::Instant::now();
        assert!(helper::run(command, b"png", Duration::from_millis(200)).is_err());
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn a_refusal_is_tried_again_and_the_last_one_reported() {
        let pauses = [Duration::ZERO; 2];
        let mut tries = 0;
        let text = helper::with_retries(&pauses, || {
            tries += 1;
            if tries < 3 { anyhow::bail!("busy") } else { Ok("text".into()) }
        });
        assert_eq!((text.unwrap().as_str(), tries), ("text", 3));

        let mut tries = 0;
        let refused = helper::with_retries(&pauses, || {
            tries += 1;
            anyhow::bail!("busy {tries}")
        });
        assert_eq!(refused.unwrap_err().to_string(), "busy 3");
    }

    /// The gallery's own screenshot, in the repository for the README, and a
    /// picture with nothing on it.
    #[test]
    #[ignore = "macOS compiles its models first: a minute, for every new test binary"]
    fn vision_reads_interface_text() {
        let shot = include_bytes!("../docs/screenshots/gallery.png");
        let text = vision::recognise(shot).expect("Vision reads it");
        for word in ["Meeting notes", "Save changes before closing?", "Spreadsheet"] {
            assert!(text.contains(word), "no {word:?} in: {text}");
        }

        let blank = image::RgbaImage::from_pixel(200, 80, image::Rgba([255, 255, 255, 255]));
        let mut png = Vec::new();
        blank
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        assert_eq!(vision::recognise(&png).expect("no text is no failure"), "");
    }
}
