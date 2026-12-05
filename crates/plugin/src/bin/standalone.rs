fn main() {
    #[cfg(target_os = "windows")]
    enable_per_monitor_dpi_awareness();

    let args = build_standalone_args(std::env::args().collect());
    nice_plug::prelude::nice_export_standalone_with_args::<video_player_vst3::VideoPlayerPlugin, _>(
        args,
    );
}

#[cfg(target_os = "windows")]
fn enable_per_monitor_dpi_awareness() {
    use windows::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, DPI_AWARENESS_CONTEXT_SYSTEM_AWARE,
        SetProcessDpiAwarenessContext,
    };
    // SAFETY: Called once at standalone process startup before any windows or graphics
    // APIs are created; Windows ignores the call if a manifest/policy already set awareness.
    unsafe {
        if SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2).is_err() {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_SYSTEM_AWARE);
        }
    }
}

fn build_standalone_args(raw_args: Vec<String>) -> Vec<String> {
    let tail = raw_args.get(1..).unwrap_or(&[]);
    if tail
        .iter()
        .any(|a| matches!(a.as_str(), "-h" | "--help" | "-V" | "--version"))
    {
        return raw_args;
    }

    #[cfg(not(target_os = "windows"))]
    {
        raw_args
    }

    #[cfg(target_os = "windows")]
    {
        let mut args = raw_args;
        let parsed = parse_standalone_flags(&args[1..]);
        if !parsed.skip_wasapi
            && (!parsed.has_sample_rate || !parsed.has_period_size)
            && let Some((sample_rate, period_size)) = detect_wasapi_output_config(
                parsed.output_device_name.as_deref(),
                parsed.requested_rate,
            )
        {
            if !parsed.has_sample_rate {
                args.push("-r".to_string());
                args.push(sample_rate.to_string());
            }
            if !parsed.has_period_size {
                args.push("-p".to_string());
                args.push(period_size.to_string());
            }
        }
        args
    }
}

#[cfg(target_os = "windows")]
struct ParsedStandaloneFlags {
    has_sample_rate: bool,
    requested_rate: Option<u32>,
    has_period_size: bool,
    skip_wasapi: bool,
    output_device_name: Option<String>,
}

#[cfg(target_os = "windows")]
fn parse_standalone_flags(tail: &[String]) -> ParsedStandaloneFlags {
    let mut parsed = ParsedStandaloneFlags {
        has_sample_rate: false,
        requested_rate: None,
        has_period_size: false,
        skip_wasapi: false,
        output_device_name: None,
    };

    let mut i = 0_usize;
    while i < tail.len() {
        let arg = tail[i].as_str();
        match arg {
            "-r" | "--sample-rate" => {
                parsed.has_sample_rate = true;
                if let Some(val) = tail.get(i + 1) {
                    parsed.requested_rate = val.parse::<f32>().ok().map(|r| r.round() as u32);
                    i += 1;
                }
            }
            a if a.starts_with("--sample-rate=") => {
                parsed.has_sample_rate = true;
                if let Some(val) = a.strip_prefix("--sample-rate=") {
                    parsed.requested_rate = val.parse::<f32>().ok().map(|r| r.round() as u32);
                }
            }
            "-p" | "--period-size" => {
                parsed.has_period_size = true;
                if tail.get(i + 1).is_some() {
                    i += 1;
                }
            }
            a if a.starts_with("--period-size=") => {
                parsed.has_period_size = true;
            }
            "-b" | "--backend" => {
                if let Some(val) = tail.get(i + 1) {
                    parsed.skip_wasapi = matches!(val.as_str(), "dummy" | "jack");
                    i += 1;
                }
            }
            a if a.starts_with("--backend=") => {
                if let Some(val) = a.strip_prefix("--backend=") {
                    parsed.skip_wasapi = matches!(val, "dummy" | "jack");
                }
            }
            "--output-device" => {
                if let Some(val) = tail.get(i + 1) {
                    parsed.output_device_name = Some(val.clone());
                    i += 1;
                }
            }
            a if a.starts_with("--output-device=") => {
                if let Some(val) = a.strip_prefix("--output-device=") {
                    parsed.output_device_name = Some(val.to_string());
                }
            }
            _ => {}
        }
        i += 1;
    }

    parsed
}

#[cfg(target_os = "windows")]
fn detect_wasapi_output_config(
    output_device_name: Option<&str>,
    requested_rate: Option<u32>,
) -> Option<(u32, u32)> {
    use cpal::traits::{DeviceTrait, HostTrait};

    let host = cpal::host_from_id(cpal::HostId::Wasapi).ok()?;
    let device = match output_device_name {
        Some(name) => host
            .output_devices()
            .ok()?
            .find(|d| d.description().ok().is_some_and(|desc| desc.name() == name))?,
        None => host.default_output_device()?,
    };

    let preferred_rate = requested_rate
        .or_else(|| device.default_output_config().ok().map(|c| c.sample_rate()))
        .unwrap_or(48_000);

    let configs: Vec<(cpal::SupportedStreamConfigRange, u32, u32)> = device
        .supported_output_configs()
        .ok()?
        .filter_map(|c| match c.buffer_size() {
            cpal::SupportedBufferSize::Range { min, max } => {
                let rate_ok = requested_rate
                    .is_none_or(|req| (c.min_sample_rate()..=c.max_sample_rate()).contains(&req));
                rate_ok.then_some((c, *min, *max))
            }
            cpal::SupportedBufferSize::Unknown => None,
        })
        .collect();

    let (best_range, min_buf, max_buf) = configs.into_iter().min_by_key(|(c, min, max)| {
        let fmt_rank = u8::from(c.sample_format() != cpal::SampleFormat::F32);
        let ch = c.channels() as usize;
        let ch_dist = if ch >= 2 {
            (0_u8, ch - 2)
        } else {
            (1_u8, 2 - ch)
        };
        let contains_pref = (c.min_sample_rate()..=c.max_sample_rate()).contains(&preferred_rate);
        let rate_rank = u8::from(!contains_pref);
        let rate_dist = if contains_pref {
            0
        } else if preferred_rate < c.min_sample_rate() {
            c.min_sample_rate() - preferred_rate
        } else {
            preferred_rate - c.max_sample_rate()
        };
        let period_rank = u8::from(!(*min..=*max).contains(&512));
        (fmt_rank, ch_dist, rate_rank, rate_dist, period_rank)
    })?;

    let sample_rate = if (best_range.min_sample_rate()..=best_range.max_sample_rate())
        .contains(&preferred_rate)
    {
        preferred_rate
    } else {
        best_range.max_sample_rate()
    };
    let period_size = 512_u32.clamp(min_buf, max_buf);
    Some((sample_rate, period_size))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn help_args_pass_through_unmodified() {
        let args = vec!["Video Player.exe".to_string(), "--help".to_string()];
        assert_eq!(build_standalone_args(args.clone()), args);
    }

    #[test]
    fn explicit_rate_and_period_are_not_duplicated() {
        let args = vec![
            "Video Player.exe".to_string(),
            "-r".to_string(),
            "44100".to_string(),
            "-p".to_string(),
            "441".to_string(),
        ];
        assert_eq!(build_standalone_args(args.clone()), args);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn detects_valid_wasapi_default_output_config_if_device_present() {
        use cpal::traits::HostTrait;

        let has_default = cpal::host_from_id(cpal::HostId::Wasapi)
            .ok()
            .and_then(|h| h.default_output_device())
            .is_some();
        if has_default {
            let detected = detect_wasapi_output_config(None, None);
            assert!(
                matches!(detected, Some((rate, period)) if rate > 0 && period > 0),
                "expected valid WASAPI config when default output device exists, got {detected:?}"
            );
        }
    }
}
