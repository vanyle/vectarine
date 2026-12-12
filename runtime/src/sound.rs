// We use a global audio queue to manage mixing.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;

use vectarine_plugin_sdk::sdl2;
use vectarine_plugin_sdk::sdl2::Sdl;

/// Most one-shot sounds that play at the same time. Past that, the oldest one is cut.
pub const MAX_ONE_SHOT_SOUNDS: usize = 48;

/// Limits of the pitch (playback speed) of a one-shot sound, in multiples of the original speed.
pub const MIN_PITCH: f32 = 0.25;
pub const MAX_PITCH: f32 = 4.0;

/// A one-shot sound fades out over its last samples so that it doesn't click.
const END_FADE_SAMPLES: f64 = 480.0;

/// A sound played once, with its own volume, pitch and pan. Unlike a channel, any number of them can overlap.
pub struct OneShotSound {
    /// Interleaved stereo at the output rate, shared with the resource.
    data: Rc<[f32]>,
    /// Current sample, fractional when the pitch is not 1.
    position: f64,
    /// Samples advanced per output sample: 2 is an octave higher.
    rate: f64,
    gain_left: f32,
    gain_right: f32,
}

impl OneShotSound {
    /// `pan` goes from -1 (left) to 1 (right).
    fn new(data: Rc<[f32]>, volume: f32, pitch: f32, pan: f32) -> Self {
        let pan = pan.clamp(-1.0, 1.0);
        let volume = volume.max(0.0);
        Self {
            data,
            position: 0.0,
            rate: pitch.clamp(MIN_PITCH, MAX_PITCH) as f64,
            gain_left: volume * (1.0 - pan).min(1.0),
            gain_right: volume * (1.0 + pan).min(1.0),
        }
    }

    fn sample_count(&self) -> usize {
        self.data.len() / crate::AUDIO_CHANNELS as usize
    }

    fn is_finished(&self) -> bool {
        self.position >= (self.sample_count().saturating_sub(1)) as f64
    }

    /// The next (left, right) sample, interpolated linearly between the two source samples around the position.
    fn next_sample(&mut self) -> (f32, f32) {
        let samples = self.sample_count();
        let index = self.position as usize;
        if index + 1 >= samples {
            self.position = samples as f64;
            return (0.0, 0.0);
        }
        let t = (self.position - index as f64) as f32;
        let a = index * 2;
        let b = a + 2;
        let left = self.data[a] + (self.data[b] - self.data[a]) * t;
        let right = self.data[a + 1] + (self.data[b + 1] - self.data[a + 1]) * t;
        let samples_left = samples as f64 - self.position;
        let fade = if samples_left < END_FADE_SAMPLES {
            (samples_left / END_FADE_SAMPLES) as f32
        } else {
            1.0
        };
        self.position += self.rate;
        (left * self.gain_left * fade, right * self.gain_right * fade)
    }
}

/// How much sound is mixed ahead of what plays: frames can take this long without the sound breaking up (a level
/// loading). Sounds started now are heard after at most this delay.
static DURATION_OF_BUFFER_IN_MS: f32 = 150.0;

/// A fade of the volume, applied while the sound plays (never written into the sound itself, so that a looped sound
/// doesn't fade again at every repetition).
#[derive(Debug, Clone, Copy, Default)]
pub struct Fade {
    /// Length of the fade, in samples
    pub total: usize,
    /// Samples of the fade already played
    pub done: usize,
}

impl Fade {
    fn new(total: usize) -> Option<Self> {
        if total == 0 {
            None
        } else {
            Some(Self { total, done: 0 })
        }
    }
    /// From 0 to 1 over the fade
    fn progress(&self) -> f32 {
        (self.done as f32 / self.total as f32).min(1.0)
    }
}

pub struct AudioResourceBuffer {
    pub buffer: VecDeque<f32>,
    pub progress: usize, // How many samples have been played
    pub is_playing: bool,
    pub volume: f32,
    pub is_looped: bool,
    /// The volume rising from silence when the sound starts or resumes
    pub fade_in: Option<Fade>,
    /// The volume going down to silence before the sound pauses
    pub fade_out: Option<Fade>,
    /// Samples at the end of a sound that is not looped which fade to silence (so that a sound cut short doesn't click)
    pub end_fade: usize,
}

impl Default for AudioResourceBuffer {
    fn default() -> Self {
        Self {
            buffer: VecDeque::new(),
            progress: 0,
            is_playing: false,
            is_looped: false,
            volume: 1.0,
            fade_in: None,
            fade_out: None,
            end_fade: 0,
        }
    }
}

impl AudioResourceBuffer {
    /// Clear the buffer and reset the state of the audio resource.
    pub fn clear(&mut self) {
        self.buffer.clear();
        self.progress = 0;
        self.is_playing = false;
        self.fade_in = None;
        self.fade_out = None;
    }

    /// The volume of the next sample, with the fades. Advances the fades.
    fn next_gain(&mut self) -> f32 {
        let mut gain = self.volume;
        if let Some(fade) = &mut self.fade_in {
            gain *= fade.progress();
            fade.done += 1;
            if fade.done >= fade.total {
                self.fade_in = None;
            }
        }
        if let Some(fade) = &mut self.fade_out {
            gain *= 1.0 - fade.progress();
            fade.done += 1;
            if fade.done >= fade.total {
                self.fade_out = None;
                self.is_playing = false;
            }
        }
        if !self.is_looped && self.end_fade > 0 {
            let left = self.buffer.len().saturating_sub(self.progress);
            if left < self.end_fade {
                gain *= left as f32 / self.end_fade as f32;
            }
        }
        gain
    }
}

// Invariant: ChannelId refers to an index in the audio_buffers vector of the AudioQueue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ChannelId(usize);

pub struct AudioQueue {
    /// The device sound goes to. None when there is no audio device, or when the game runs headless (automated
    /// tests): sounds still load and keep their state, but nothing is heard.
    pub audio_queue: Option<sdl2::audio::AudioQueue<f32>>,
    pub audio_buffers: HashMap<ChannelId, AudioResourceBuffer>,
    /// Oldest first.
    pub one_shot_sounds: Vec<OneShotSound>,
}

impl AudioQueue {
    pub fn new(audio_queue: Option<sdl2::audio::AudioQueue<f32>>) -> Self {
        Self {
            audio_queue,
            audio_buffers: HashMap::new(),
            one_shot_sounds: Vec::new(),
        }
    }

    pub fn add_one_shot_sound(&mut self, data: Rc<[f32]>, volume: f32, pitch: f32, pan: f32) {
        if data.len() < 2 * crate::AUDIO_CHANNELS as usize {
            return;
        }
        if self.one_shot_sounds.len() >= MAX_ONE_SHOT_SOUNDS {
            self.one_shot_sounds.remove(0);
        }
        self.one_shot_sounds
            .push(OneShotSound::new(data, volume, pitch, pan));
    }

    /// Mix the next `samples_to_advance` samples (interleaved stereo) of every sound playing.
    pub fn mix_audio(&mut self, samples_to_advance: usize) -> Vec<f32> {
        let mut output = vec![0.0; samples_to_advance];

        for sound in self.one_shot_sounds.iter_mut() {
            for sample in output.as_chunks_mut::<2>().0 {
                if sound.is_finished() {
                    break;
                }
                let (left, right) = sound.next_sample();
                sample[0] += left;
                sample[1] += right;
            }
        }
        self.one_shot_sounds.retain(|sound| !sound.is_finished());

        for buffer in self.audio_buffers.values_mut() {
            if buffer.progress >= buffer.buffer.len() {
                if buffer.is_looped {
                    buffer.progress = 0;
                } else {
                    buffer.is_playing = false;
                }
            }
            if buffer.buffer.is_empty() {
                continue;
            }

            for output_sample in output.iter_mut() {
                if !buffer.is_playing {
                    break;
                }
                let sample = *buffer.buffer.get(buffer.progress).unwrap_or(&0.0);
                *output_sample += sample * buffer.next_gain();
                if buffer.is_looped {
                    // branch prediction makes this basically free.
                    buffer.progress = (buffer.progress + 1).rem_euclid(buffer.buffer.len());
                } else {
                    buffer.progress = std::cmp::min(buffer.progress + 1, buffer.buffer.len());
                    if buffer.progress >= buffer.buffer.len() {
                        buffer.is_playing = false;
                    }
                }
            }
        }
        output
    }
}

thread_local! {
    static AUDIO_QUEUE: RefCell<Option<AudioQueue>> = const { RefCell::new(None) };
}

pub fn init_sound_system(sdl: &Sdl) {
    let audio = sdl.audio();
    let audio = match audio {
        Ok(audio) => audio,
        Err(audio_err) => {
            println!(
                "Failed to initialize audio subsystem: {:?}. Audio will be disabled.",
                audio_err
            );
            return; // Sounds still load and play silently (see with_audio_queue)
        }
    };

    let desired_spec = sdl2::audio::AudioSpecDesired {
        freq: Some(crate::AUDIO_SAMPLE_FREQUENCY),
        channels: Some(crate::AUDIO_CHANNELS as u8), // stereo
        samples: None,                               // default sample size
    };

    let audio_queue = match audio.open_queue::<f32, Option<&str>>(None, &desired_spec) {
        Ok(audio_queue) => Some(audio_queue),
        Err(err) => {
            println!("Failed to open an audio device: {:?}. Audio will be disabled.", err);
            None
        }
    };

    AUDIO_QUEUE.with_borrow_mut(|global_audio_queue| {
        *global_audio_queue = Some(AudioQueue::new(audio_queue));
    });
}

/// Run `f` with the audio queue. Without a sound system (no audio device, or a headless run of the tests), a silent
/// queue is created: sounds load and keep their state, but are never heard.
fn with_audio_queue<T>(f: impl FnOnce(&mut AudioQueue) -> T) -> T {
    AUDIO_QUEUE.with_borrow_mut(|global_audio_queue| {
        let audio_queue = global_audio_queue.get_or_insert_with(|| AudioQueue::new(None));
        f(audio_queue)
    })
}

/// Return a new channel id that can be used to play audio.
pub fn get_available_channel() -> ChannelId {
    with_audio_queue(|audio_queue| {
        let channel_id = ChannelId(audio_queue.audio_buffers.len());
        audio_queue
            .audio_buffers
            .insert(channel_id, AudioResourceBuffer::default());
        channel_id
    })
}

pub fn get_audio_buffer<F, T>(channel_id: ChannelId, f: F) -> T
where
    F: FnOnce(&mut AudioResourceBuffer) -> T,
{
    with_audio_queue(|audio_queue| {
        let audio_buffer = audio_queue
            .audio_buffers
            .entry(channel_id)
            .or_default();
        f(audio_buffer)
    })
}

/// Samples (interleaved stereo) played in `ms` milliseconds
fn samples_in_ms(ms: f32) -> usize {
    (ms * crate::AUDIO_CHANNELS as f32 * crate::AUDIO_SAMPLE_FREQUENCY as f32 / 1000.0) as usize
}

/// Start playing `data_to_play` on a channel, from its beginning. The volume rises over `fade_in_ms`; a sound that is not
/// looped fades to silence over its last `end_fade_ms`. The fades are applied while the sound plays: the sound itself
/// is kept as it is (a looped sound doesn't fade in again at every repetition).
pub fn set_sound_data_to_channel(
    channel_id: ChannelId,
    data_to_play: &[f32],
    fade_in_ms: f32,
    end_fade_ms: f32,
    looped: bool,
) {
    get_audio_buffer(channel_id, |audio_buffer| {
        audio_buffer.clear();
        audio_buffer.buffer.extend(data_to_play.iter().copied());
        audio_buffer.is_looped = looped;
        audio_buffer.progress = 0;
        audio_buffer.fade_in = Fade::new(samples_in_ms(fade_in_ms));
        audio_buffer.end_fade = samples_in_ms(end_fade_ms).min(data_to_play.len() / 4);
        audio_buffer.is_playing = true;
    });
}

/// Add `data_to_play` after what the channel already plays.
pub fn add_sound_data_to_channel(channel_id: ChannelId, data_to_play: &[f32], looped: bool) {
    get_audio_buffer(channel_id, |audio_buffer| {
        audio_buffer.buffer.extend(data_to_play.iter().copied());
        audio_buffer.is_looped = looped;
    });
}

/// Play again a paused sound from where it was, its volume rising over `fade_in_ms`.
pub fn resume_audio(channel_id: ChannelId, fade_in_ms: f32) {
    get_audio_buffer(channel_id, |audio_buffer| {
        audio_buffer.is_playing = true;
        audio_buffer.fade_out = None;
        audio_buffer.fade_in = Fade::new(samples_in_ms(fade_in_ms));
    });
}

/// Pause a sound, its volume going down to silence over `fade_out_ms` first (0: at once).
pub fn pause_audio(channel_id: ChannelId, fade_out_ms: f32) {
    get_audio_buffer(channel_id, |audio_buffer| {
        let samples = samples_in_ms(fade_out_ms);
        if samples == 0 || !audio_buffer.is_playing {
            audio_buffer.is_playing = false;
            audio_buffer.fade_out = None;
        } else {
            audio_buffer.fade_out = Fade::new(samples);
        }
    });
}

pub fn set_volume(channel_id: ChannelId, volume: f32) {
    get_audio_buffer(channel_id, |audio_buffer| {
        audio_buffer.volume = volume;
    });
}

pub fn get_volume(channel_id: ChannelId) -> f32 {
    get_audio_buffer(channel_id, |audio_buffer| audio_buffer.volume)
}

pub fn is_playing(channel_id: ChannelId) -> bool {
    get_audio_buffer(channel_id, |audio_buffer| audio_buffer.is_playing)
}

/// Play `data` once, on top of whatever else plays. `pitch` is the playback speed (2 is an octave higher), `pan`
/// goes from -1 (left) to 1 (right).
pub fn play_one_shot(data: Rc<[f32]>, volume: f32, pitch: f32, pan: f32) {
    with_audio_queue(|audio_queue| {
        // Without a device nothing is mixed, so the sounds would only pile up.
        if audio_queue.audio_queue.is_none() {
            return;
        }
        audio_queue.add_one_shot_sound(data, volume, pitch, pan);
    });
}

pub fn flush_all_samples() {
    AUDIO_QUEUE.with_borrow_mut(|global_audio_queue| {
        let Some(global_audio_queue) = global_audio_queue else {
            return;
        };
        if let Some(audio_queue) = &global_audio_queue.audio_queue {
            audio_queue.clear();
        }
        global_audio_queue.audio_buffers.clear();
        global_audio_queue.one_shot_sounds.clear();
    });
}

/// You need to call this regularly for the sound system to work: at least once every DURATION_OF_BUFFER_IN_MS
/// (every frame).
pub fn update_sound_system() {
    let desired_samples = samples_in_ms(DURATION_OF_BUFFER_IN_MS);

    AUDIO_QUEUE.with_borrow_mut(|global_audio_queue| {
        let Some(global_audio_queue) = global_audio_queue else {
            return;
        };
        let Some(device) = &global_audio_queue.audio_queue else {
            return; // No device: nothing is heard, and nothing plays on
        };
        // The device counts what it still has to play in bytes, our samples are f32
        let queued_samples = device.size() as usize / size_of::<f32>();
        let samples_to_append = desired_samples.saturating_sub(queued_samples);
        if samples_to_append > 0 {
            let samples = global_audio_queue.mix_audio(samples_to_append);
            let Some(device) = &global_audio_queue.audio_queue else {
                return;
            };
            if let Err(result) = device.queue_audio(&samples) {
                println!("Failed to queue audio: {:?}", result);
            }
            // Resume all the time, we manage the bytes ourselves.
            device.resume();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stereo sound of `samples` samples, all at the same level.
    fn constant(level: f32, samples: usize) -> Rc<[f32]> {
        Rc::from(vec![level; samples * 2].into_boxed_slice())
    }

    fn queue() -> AudioQueue {
        AudioQueue::new(None)
    }

    #[test]
    fn one_shot_sound_plays_at_its_volume_and_ends() {
        let mut q = queue();
        q.add_one_shot_sound(constant(1.0, 2000), 0.5, 1.0, 0.0);
        let out = q.mix_audio(2 * 100);
        assert!((out[0] - 0.5).abs() < 1e-5 && (out[1] - 0.5).abs() < 1e-5);
        assert!((out[198] - 0.5).abs() < 1e-5);
        assert_eq!(q.one_shot_sounds.len(), 1);
        let _ = q.mix_audio(2 * 5000);
        assert!(q.one_shot_sounds.is_empty());
    }

    #[test]
    fn pan_moves_a_one_shot_sound_between_the_speakers() {
        let mut left = queue();
        left.add_one_shot_sound(constant(1.0, 2000), 1.0, 1.0, -1.0);
        let out = left.mix_audio(2 * 10);
        assert!((out[0] - 1.0).abs() < 1e-5);
        assert!(out[1].abs() < 1e-5);

        let mut right = queue();
        right.add_one_shot_sound(constant(1.0, 2000), 1.0, 1.0, 1.0);
        let out = right.mix_audio(2 * 10);
        assert!(out[0].abs() < 1e-5);
        assert!((out[1] - 1.0).abs() < 1e-5);
    }

    #[test]
    fn higher_pitch_plays_faster() {
        let mut normal = queue();
        normal.add_one_shot_sound(constant(1.0, 4000), 1.0, 1.0, 0.0);
        let mut octave = queue();
        octave.add_one_shot_sound(constant(1.0, 4000), 1.0, 2.0, 0.0);
        // After 2100 samples the octave sound (2000 samples long once sped up) is done, the normal one is not.
        let _ = normal.mix_audio(2 * 2100);
        let _ = octave.mix_audio(2 * 2100);
        assert_eq!(normal.one_shot_sounds.len(), 1);
        assert!(octave.one_shot_sounds.is_empty());
    }

    #[test]
    fn pitch_is_kept_in_range() {
        let sound = OneShotSound::new(constant(1.0, 100), 1.0, 100.0, 0.0);
        assert_eq!(sound.rate, MAX_PITCH as f64);
        let sound = OneShotSound::new(constant(1.0, 100), 1.0, 0.0, 0.0);
        assert_eq!(sound.rate, MIN_PITCH as f64);
    }

    #[test]
    fn one_shot_sounds_overlap_and_add_up() {
        let mut q = queue();
        q.add_one_shot_sound(constant(0.25, 2000), 1.0, 1.0, 0.0);
        q.add_one_shot_sound(constant(0.25, 2000), 1.0, 1.0, 0.0);
        let out = q.mix_audio(2 * 10);
        assert!((out[0] - 0.5).abs() < 1e-5);
    }

    #[test]
    fn the_oldest_one_shot_sound_is_cut_when_there_are_too_many() {
        let mut q = queue();
        for i in 0..MAX_ONE_SHOT_SOUNDS + 5 {
            q.add_one_shot_sound(constant(i as f32 / 100.0, 2000), 1.0, 1.0, 0.0);
        }
        assert_eq!(q.one_shot_sounds.len(), MAX_ONE_SHOT_SOUNDS);
        // Levels 0.00 to 0.04 were cut, so the oldest left is 0.05.
        assert!((q.one_shot_sounds[0].data[0] - 0.05).abs() < 1e-6);
    }

    #[test]
    fn the_end_of_a_one_shot_sound_fades_out_without_a_click() {
        let mut q = queue();
        q.add_one_shot_sound(constant(1.0, 1000), 1.0, 1.0, 0.0);
        let out = q.mix_audio(2 * 1000);
        let last_sample = out[2 * 997];
        assert!(last_sample < 0.05, "last sample was {last_sample}");
        let mut previous = f32::MAX;
        for sample in out.as_chunks::<2>().0.iter().skip(520) {
            assert!(sample[0] <= previous + 1e-6);
            previous = sample[0];
        }
    }

    #[test]
    fn a_sound_that_is_too_short_is_ignored() {
        let mut q = queue();
        q.add_one_shot_sound(Rc::from(vec![1.0f32; 2].into_boxed_slice()), 1.0, 1.0, 0.0);
        assert!(q.one_shot_sounds.is_empty());
    }

    #[test]
    fn one_shot_sounds_do_not_change_what_a_channel_plays() {
        let mut q = queue();
        let channel = ChannelId(0);
        let mut buffer = AudioResourceBuffer::default();
        buffer.buffer.extend(vec![0.1f32; 2000]);
        buffer.is_playing = true;
        q.audio_buffers.insert(channel, buffer);
        q.add_one_shot_sound(constant(0.25, 2000), 1.0, 1.0, 0.0);
        let out = q.mix_audio(2 * 10);
        assert!((out[0] - 0.35).abs() < 1e-5);
    }
}
