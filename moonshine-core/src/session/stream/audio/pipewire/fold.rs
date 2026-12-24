//! Plays one speaker layout on another.

use crate::session::stream::audio::AudioChannels;

/// The channels of every layout, in their order; a layout has the first of them.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Speaker {
	FrontLeft,
	FrontRight,
	FrontCenter,
	Lfe,
	RearLeft,
	RearRight,
	SideLeft,
	SideRight,
	TopFrontLeft,
	TopFrontRight,
	TopRearLeft,
	TopRearRight,
}

use Speaker::*;

const SPEAKERS: [Speaker; 12] = [
	FrontLeft,
	FrontRight,
	FrontCenter,
	Lfe,
	RearLeft,
	RearRight,
	SideLeft,
	SideRight,
	TopFrontLeft,
	TopFrontRight,
	TopRearLeft,
	TopRearRight,
];

const HALF_POWER: f32 = std::f32::consts::FRAC_1_SQRT_2;

/// Where a speaker that the layout lacks is heard instead, after ITU-R BS.775.
fn nearest(speaker: Speaker) -> &'static [(Speaker, f32)] {
	match speaker {
		FrontLeft | FrontRight => &[],
		FrontCenter => &[(FrontLeft, HALF_POWER), (FrontRight, HALF_POWER)],
		Lfe => &[(FrontLeft, HALF_POWER / 2.0), (FrontRight, HALF_POWER / 2.0)],
		RearLeft => &[(FrontLeft, HALF_POWER)],
		RearRight => &[(FrontRight, HALF_POWER)],
		SideLeft => &[(RearLeft, HALF_POWER), (FrontLeft, HALF_POWER)],
		SideRight => &[(RearRight, HALF_POWER), (FrontRight, HALF_POWER)],
		TopFrontLeft => &[(FrontLeft, HALF_POWER)],
		TopFrontRight => &[(FrontRight, HALF_POWER)],
		TopRearLeft => &[(RearLeft, HALF_POWER), (FrontLeft, HALF_POWER / 2.0)],
		TopRearRight => &[(RearRight, HALF_POWER), (FrontRight, HALF_POWER / 2.0)],
	}
}

/// Add `samples` in the layout `from` to `mix` in the layout `to`.
pub(super) fn add(samples: &[f32], from: AudioChannels, mix: &mut [f32], to: AudioChannels) {
	if from == to {
		for (out, sample) in mix.iter_mut().zip(samples) {
			*out += sample;
		}
		return;
	}
	let (from, to) = (from as usize, to as usize);
	let present = |speaker: Speaker| (speaker as usize) < to;
	for (channel, speaker) in SPEAKERS[..from].iter().enumerate() {
		let mut play = |target: Speaker, gain: f32| {
			for (frame, out) in samples.chunks_exact(from).zip(mix.chunks_exact_mut(to)) {
				out[target as usize] += frame[channel] * gain;
			}
		};
		if present(*speaker) {
			play(*speaker, 1.0);
			continue;
		}
		let targets = nearest(*speaker);
		// The center and LFE are shared between both sides; the others go to the
		// first speaker of theirs that the layout has.
		let single = !matches!(speaker, FrontCenter | Lfe);
		for (target, gain) in
			targets
				.iter()
				.filter(|(target, _)| present(*target))
				.take(if single { 1 } else { targets.len() })
		{
			play(*target, *gain);
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use AudioChannels::*;

	/// One frame whose channel `n` holds `n + 1`.
	fn fold(from: AudioChannels, to: AudioChannels) -> Vec<f32> {
		let samples: Vec<f32> = (1..=from as usize).map(|n| n as f32).collect();
		let mut mix = vec![0.0; to as usize];
		add(&samples, from, &mut mix, to);
		mix
	}

	#[test]
	fn channels_keep_their_speakers_or_fold_into_the_nearest() {
		const G: f32 = HALF_POWER;
		assert_eq!(fold(Stereo, Stereo), [1.0, 2.0]);
		assert_eq!(fold(Stereo, Surround51), [1.0, 2.0, 0.0, 0.0, 0.0, 0.0]);
		let heights = fold(Surround714, Surround71);
		let expected = [
			1.0 + 9.0 * G,
			2.0 + 10.0 * G,
			3.0,
			4.0,
			5.0 + 11.0 * G,
			6.0 + 12.0 * G,
			7.0,
			8.0,
		];
		assert_eq!(heights, expected);
		assert_eq!(fold(Surround51, Surround71), [1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 0.0, 0.0]);
		assert_eq!(
			fold(Surround71, Surround51),
			[1.0, 2.0, 3.0, 4.0, 5.0 + 7.0 * G, 6.0 + 8.0 * G]
		);
		let close = |mix: Vec<f32>, expected: [f32; 2]| {
			assert!(
				mix.iter().zip(expected).all(|(a, b)| (a - b).abs() < 1e-5),
				"{mix:?} {expected:?}"
			);
		};
		close(
			fold(Surround51, Stereo),
			[1.0 + 5.0 * G + 5.0 * G, 2.0 + 5.0 * G + 6.0 * G],
		);
		close(
			fold(Surround71, Stereo),
			[1.0 + 5.0 * G + 12.0 * G, 2.0 + 5.0 * G + 14.0 * G],
		);
	}

	#[test]
	fn sounds_add_up() {
		let mut mix = [0.1, 0.2];
		add(&[0.3, 0.4], Stereo, &mut mix, Stereo);
		assert!((mix[0] - 0.4).abs() < 1e-6 && (mix[1] - 0.6).abs() < 1e-6);
	}
}
