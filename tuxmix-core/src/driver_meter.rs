// SPDX-License-Identifier: MIT

//! Babyface Pro meters on the ALSA PCM control interface. Both driver
//! variants expose twelve channels in device order, without the host FX
//! pair. Only the 0x85 variant measures outputs after the mixer.
//!
//! A read consumes a peak or over interval. Probe metadata only, then
//! take one snapshot per meters() call for all the other accessors.

use std::cell::RefCell;
use std::ffi::CString;

use alsa::ctl::{ElemId, ElemIface, ElemType, ElemValue};
use alsa::{Ctl, HCtl};

use crate::device::RmsLevels;

const CHANNELS: usize = 12;
const FULL_SCALE: f32 = 0x7f_ffff as f32;
type Raw = [i32; CHANNELS];

/// Longest consecutive run of full-scale PCM samples on each channel.
/// The hardware output meters do not report sample runs.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct MeterOvers {
    pub inputs: [u32; CHANNELS],
    pub playbacks: [u32; CHANNELS],
}

struct Pair {
    peak: ElemId,
    rms: ElemId,
}

struct Controls {
    inputs: Pair,
    playbacks: Pair,
    outputs: Option<Pair>,
    overs: Option<(ElemId, ElemId)>,
}

impl Controls {
    fn probe(available: impl Fn(&ElemId) -> bool) -> Option<Self> {
        let find = |name: &str| {
            let mut id = ElemId::new(ElemIface::PCM);
            id.set_name(&CString::new(name).ok()?);
            available(&id).then_some(id)
        };
        let pair = |bank: &str| {
            Some(Pair {
                peak: find(&format!("{bank} Meter Peak"))?,
                rms: find(&format!("{bank} Meter RMS"))?,
            })
        };
        Some(Self {
            inputs: pair("Capture")?,
            playbacks: pair("Playback")?,
            outputs: pair("Output"),
            overs: find("Capture Meter Overs").zip(find("Playback Meter Overs")),
        })
    }

    fn read(&self, read: impl Fn(&ElemId) -> Option<Raw>) -> Option<Snapshot> {
        let amplitudes =
            |id: &ElemId| Some(read(id)?.map(|v| (v as f32 / FULL_SCALE).clamp(0.0, 1.0)));
        let bank = |pair: &Pair| {
            Some(Levels {
                peak: amplitudes(&pair.peak)?,
                rms: amplitudes(&pair.rms)?,
            })
        };
        // Keep peak and RMS reads together. The hardware driver shares
        // a single 0x85 packet across controls read in the same tick.
        let inputs = bank(&self.inputs)?;
        let playbacks = bank(&self.playbacks)?;
        let outputs = self.outputs.as_ref().and_then(bank);
        let overs = self.overs.as_ref().and_then(|(i, p)| {
            let runs = |id: &ElemId| Some(read(id)?.map(|n| n.max(0) as u32));
            Some(MeterOvers {
                inputs: runs(i)?,
                playbacks: runs(p)?,
            })
        });
        Some(Snapshot {
            inputs,
            playbacks,
            outputs,
            overs,
        })
    }
}

struct Levels {
    peak: [f32; CHANNELS],
    rms: [f32; CHANNELS],
}

struct Snapshot {
    inputs: Levels,
    playbacks: Levels,
    outputs: Option<Levels>,
    overs: Option<MeterOvers>,
}

impl Snapshot {
    fn rms(&self) -> RmsLevels {
        RmsLevels {
            inputs: self.inputs.rms.to_vec(),
            playbacks: self.playbacks.rms.to_vec(),
            outputs: self
                .outputs
                .as_ref()
                .map(|o| o.rms.to_vec())
                .unwrap_or_default(),
        }
    }
}

pub(crate) struct DriverMeters {
    ctl: Ctl,
    controls: Controls,
    last: RefCell<Option<Snapshot>>,
}

impl DriverMeters {
    pub fn open(card: &str) -> Option<Self> {
        // HCtl exposes metadata. Keep only the plain control handle for
        // polling so we do not stay subscribed to mixer events.
        let hctl = HCtl::new(card, true).ok()?;
        hctl.load().ok()?;
        let controls = Controls::probe(|id| {
            hctl.find_elem(id)
                .and_then(|e| e.info().ok())
                .is_some_and(|info| {
                    info.get_type() == ElemType::Integer && info.get_count() == CHANNELS as u32
                })
        })?;
        let ctl = Ctl::new(card, false).ok()?;
        log::info!(
            "Babyface ALSA meters on {card} (output controls: {})",
            controls.outputs.is_some()
        );
        Some(Self {
            ctl,
            controls,
            last: RefCell::new(None),
        })
    }

    fn read_raw(&self, id: &ElemId) -> Option<Raw> {
        let mut value = ElemValue::new(ElemType::Integer).ok()?;
        value.set_id(id);
        self.ctl.elem_read(&mut value).ok()?;
        let mut out = [0; CHANNELS];
        for (i, v) in out.iter_mut().enumerate() {
            *v = value.get_integer(i as u32)?;
        }
        Some(out)
    }

    pub fn drain(&self) -> Option<Vec<f32>> {
        // On an I/O failure clear the last frame rather than showing
        // stale peaks. The next tick retries on the same card handle.
        let mut last = self.last.borrow_mut();
        *last = self.controls.read(|id| self.read_raw(id));
        Some(last.as_ref()?.inputs.peak.to_vec())
    }

    pub fn playback(&self) -> Option<Vec<f32>> {
        Some(self.last.borrow().as_ref()?.playbacks.peak.to_vec())
    }

    pub fn output(&self) -> Option<Vec<f32>> {
        Some(self.last.borrow().as_ref()?.outputs.as_ref()?.peak.to_vec())
    }

    pub fn rms(&self) -> Option<RmsLevels> {
        self.last.borrow().as_ref().map(Snapshot::rms)
    }

    pub fn overs(&self) -> Option<MeterOvers> {
        self.last.borrow().as_ref()?.overs
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    const PCM: [&str; 6] = [
        "Capture Meter Peak",
        "Capture Meter RMS",
        "Capture Meter Overs",
        "Playback Meter Peak",
        "Playback Meter RMS",
        "Playback Meter Overs",
    ];

    #[test]
    fn old_and_incomplete_drivers_leave_the_existing_sources_available() {
        assert!(Controls::probe(|_| false).is_none());
        for missing in [
            "Capture Meter Peak",
            "Capture Meter RMS",
            "Playback Meter Peak",
            "Playback Meter RMS",
        ] {
            assert!(Controls::probe(|id| id.get_name().unwrap() != missing).is_none());
        }
    }

    #[test]
    fn pcm_driver_supplies_six_controls_in_device_order() {
        let controls = Controls::probe(|id| {
            assert_eq!(id.get_interface(), ElemIface::PCM);
            PCM.contains(&id.get_name().unwrap())
        })
        .unwrap();
        let seen = RefCell::new(HashSet::new());
        let frame = controls
            .read(|id| {
                let name = id.get_name().unwrap();
                assert!(
                    seen.borrow_mut().insert(name.to_owned()),
                    "second drain of {name}"
                );
                let mut raw = [0; CHANNELS];
                match name {
                    "Capture Meter Peak" => raw[4] = 0x7f_ffff,
                    "Capture Meter RMS" => raw[4] = 0x5a_8279,
                    "Capture Meter Overs" => raw[4] = 5,
                    "Playback Meter Peak" => raw[11] = 0x40_0000,
                    "Playback Meter RMS" => raw[11] = 0x20_0000,
                    "Playback Meter Overs" => raw[11] = 3,
                    _ => panic!("unexpected {name}"),
                }
                Some(raw)
            })
            .unwrap();
        assert_eq!(seen.borrow().len(), 6);
        assert_eq!(frame.inputs.peak[4], 1.0);
        assert!((frame.rms().inputs[4] - std::f32::consts::FRAC_1_SQRT_2).abs() < 1e-5);
        assert!((frame.playbacks.peak[11] - 0.5).abs() < 1e-6);
        assert!((frame.rms().playbacks[11] - 0.25).abs() < 1e-6);
        assert_eq!(frame.overs.unwrap().inputs[4], 5);
        assert_eq!(frame.overs.unwrap().playbacks[11], 3);
        assert!(frame.outputs.is_none() && frame.rms().outputs.is_empty());
    }

    #[test]
    fn hardware_driver_reports_outputs_without_inventing_output_overs() {
        let controls = Controls::probe(|_| true).unwrap();
        let frame = controls
            .read(|id| {
                let mut raw = [0; CHANNELS];
                match id.get_name().unwrap() {
                    "Output Meter Peak" => raw[2] = 0x80_0000,
                    "Output Meter RMS" => raw[2] = 0x40_0000,
                    name if PCM.contains(&name) => raw[2] = -1,
                    other => panic!("unexpected {other}"),
                }
                Some(raw)
            })
            .unwrap();
        assert_eq!(frame.outputs.as_ref().unwrap().peak[2], 1.0);
        assert!((frame.rms().outputs[2] - 0.5).abs() < 1e-6);
        assert_eq!(frame.inputs.peak[2], 0.0);
        assert_eq!(frame.overs.unwrap().inputs[2], 0);
    }

    #[test]
    fn partial_banks_and_read_errors_do_not_masquerade_as_silence() {
        let controls = Controls::probe(|id| {
            !matches!(
                id.get_name().unwrap(),
                "Output Meter RMS" | "Capture Meter Overs"
            )
        })
        .unwrap();
        let frame = controls.read(|_| Some([0; CHANNELS])).unwrap();
        assert!(frame.outputs.is_none() && frame.overs.is_none());

        let controls = Controls::probe(|_| true).unwrap();
        let read_except = |missing: &str| {
            controls.read(|id| (id.get_name().unwrap() != missing).then_some([1; CHANNELS]))
        };
        assert!(read_except("Playback Meter RMS").is_none());
        let frame = read_except("Output Meter Peak").unwrap();
        assert!(frame.outputs.is_none() && frame.inputs.peak[0] > 0.0);
        assert!(read_except("Capture Meter Overs").unwrap().overs.is_none());
    }
}
