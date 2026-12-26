/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/AtomicRefCounted.h>
#include <AK/Function.h>
#include <AK/HashMap.h>
#include <AK/HashTable.h>
#include <AK/Mutex.h>
#include <AK/NonnullRefPtr.h>
#include <AK/Optional.h>
#include <AK/RefPtr.h>
#include <AK/Time.h>
#include <AK/Vector.h>
#include <LibAudio/Audibility.h>
#include <LibAudio/PlaybackGroupId.h>
#include <LibAudio/PlaybackStream.h>
#include <LibAudio/SharedAudioFrameRing.h>
#include <LibCore/Forward.h>

namespace Audio {

using MixerClientId = u64;

enum class PlaybackGroupAuthorization : u8 {
    Unauthorized,
    Authorized,
};

enum class PlaybackGroupMuteState : u8 {
    Unmuted,
    Muted,
};

// The peak, about -72 dBFS, at which an authorized group's combined sound counts as audible, after its streams' gain
// and whether or not the group is muted.
static constexpr float AUDIBLE_PEAK = 1.0f / 4096;

// How long the device stream keeps playing a mix that has become inaudible, before it is released.
static constexpr AK::Duration SILENCE_BEFORE_RELEASING_DEVICE = AK::Duration::from_seconds(30);

// Mixes the shared rings of one tab's client streams into one output device stream, which plays only while some
// client is playing or draining. With a silent stream, the device stream plays only while the mix is audible as well;
// the silent stream takes the mix at the same pace the rest of the time, so that the clients' clocks keep running.
class PlaybackStreamMixer : public AtomicRefCounted<PlaybackStreamMixer> {
public:
    using DeviceStreamFactory = Function<NonnullRefPtr<PlaybackStream::CreatePromise>(OutputState, u32 target_latency_ms, PlaybackStream::AudioDataRequestCallback)>;

    // Makes a suspended stream in the device's format that discards what it is given.
    using SilentStreamFactory = Function<NonnullRefPtr<PlaybackStream>(SampleSpecification const&, PlaybackStream::AudioDataRequestCallback)>;

    // Control thread. The device stream opens suspended through the factory.
    static NonnullRefPtr<PlaybackStreamMixer> create(Core::EventLoop& control_loop, u32 target_latency_ms, DeviceStreamFactory, AK::Duration audibility_smoothing = AUDIBILITY_SMOOTHING, SilentStreamFactory = nullptr, AK::Duration silence_before_releasing_device = SILENCE_BEFORE_RELEASING_DEVICE);

    // Control thread. A group becomes audible as soon as it is heard, and inaudible once the smoothing has passed since
    // it last was, or at once when it is revoked or the mixer is let go of.
    Function<void(PlaybackGroupId, Audibility)> on_group_audibility_changed;
    void report_every_group_inaudible();
    ~PlaybackStreamMixer();

    // Control thread. The device stream was lost and every client was removed with it, since the rings are in its format;
    // a new device stream is opening, which new clients wait for in when_device_ready().
    Function<void()> on_device_lost;

    // Control thread. Runs once the device stream is open or has failed to open; at once if that is already known.
    using DeviceReadyCallback = Function<void(ErrorOr<SampleSpecification> const&)>;
    void when_device_ready(DeviceReadyCallback);
    Optional<SampleSpecification> const& device_sample_specification() const { return m_device_sample_specification; }
    u32 device_target_latency_ms() const { return m_device_target_latency_ms; }

    // Control thread. Rings must be in the device format. A client is mixed only while its group is authorized and
    // unmuted; otherwise, and while it has no group, its frames are consumed into nothing.
    // The device is told the shortest target latency among the active clients.
    void add_client(MixerClientId, SharedAudioFrameRing, float gain, Optional<PlaybackGroupId>, u32 target_latency_ms);
    void set_client_group(MixerClientId, Optional<PlaybackGroupId>);
    void set_group_authorization(PlaybackGroupId, PlaybackGroupAuthorization);
    void set_group_mute_state(PlaybackGroupId, PlaybackGroupMuteState);
    void remove_client(MixerClientId);
    void resume_client(MixerClientId);
    // on_drained runs on the control thread once the ring has played out, or at once if the drain is made moot.
    void drain_client(MixerClientId, Function<void()> on_drained);
    void discard_client(MixerClientId);
    void set_client_gain(MixerClientId, float gain);

    bool has_clients() const;
    size_t active_client_count() const { return m_active_client_count; }

private:
    enum class ClientState : u8 {
        Suspended,
        Playing,
        Draining,
        // The ring ran empty; the client stays active until the device has played what it took.
        Drained,
    };

    struct Client {
        SharedAudioFrameRing ring;
        float gain { 1 };
        Optional<PlaybackGroupId> group;
        u32 target_latency_ms { 0 };
        ClientState state { ClientState::Suspended };
        Function<void()> on_drained;
        // When the device will have played the last frame consumed from this ring.
        i64 played_at_ns { 0 };
        // So many of the next frames are known not to be heard at the gain.
        size_t unheard_frames { 0 };
        float unheard_at_gain { 0 };

        void take(size_t frame_count)
        {
            auto frames_taken = ring.discard(frame_count);
            unheard_frames -= min(unheard_frames, frames_taken);
        }
    };

    // The stream that takes the mix.
    enum class Output : u8 {
        Device,
        Silent,
    };

    // Shared with the device callback, which may still be running while the mixer is torn down.
    class MixState : public AtomicRefCounted<MixState> {
    public:
        MixState(Core::EventLoop& control_loop, AK::Duration silence_before_releasing_device)
            : m_control_loop(control_loop)
            , m_silence_before_releasing_device_ns(silence_before_releasing_device.to_nanoseconds())
        {
        }

        // The stream that is not the current output gets silence and consumes nothing.
        ReadonlySpan<float> mix_into(Span<float> buffer, MonotonicTime buffer_starts_playing_at, Output);

        // Tells the device of another gain for the only sound it holds, if it can still correct that.
        void gain_may_have_changed();
        void playing_output_changed();
        // Takes from the clients what belongs to the time between two outputs, or returns how much of the buffer the last
        // output has played already.
        size_t follow_on(Span<float> buffer, MonotonicTime buffer_starts_playing_at);
        // How many frames come before the first that is heard, as far as the clients have given them, and how many
        // clients may be heard at all.
        struct NextSound {
            Optional<size_t> frames_before;
            size_t client_count { 0 };
        };
        NextSound find_next_sound();
        static bool takes_frames(Client const& client) { return client.state == ClientState::Playing || client.state == ClientState::Draining; }
        void device_is_no_longer_awaited();
        float heard_gain(Client const&) const;

        Core::EventLoop& m_control_loop;
        // Written on the control thread only; the drain completions it posts there check it before use.
        PlaybackStreamMixer* m_mixer { nullptr };

        Mutex m_mutex;
        HashMap<MixerClientId, Client> m_clients;
        HashTable<PlaybackGroupId> m_authorized_groups;
        HashTable<PlaybackGroupId> m_muted_groups;

        // The combined sound of each authorized group's streams in the current device buffer, and its peak.
        struct GroupMix {
            Vector<float> samples;
            bool has_samples { false };
            float peak { 0 };
        };
        HashMap<PlaybackGroupId, GroupMix> m_group_mixes;
        // When the device plays the last buffer in which each group was heard, while it still counts as audible.
        HashMap<PlaybackGroupId, i64> m_audible_until_ns;

        i64 const m_silence_before_releasing_device_ns { 0 };
        // The device is the only output unless there is a silent stream to take its place.
        bool m_has_silent_stream { false };
        bool m_device_is_unusable { false };
        Output m_output { Output::Device };
        u32 m_sample_rate { 0 };
        u32 m_channel_count { 0 };
        // When the device plays the last buffer whose mix was audible.
        i64 m_output_audible_until_ns { 0 };
        // The device while the mixer holds it, and the only client in the last buffer that it was given, if there was
        // only one, with the gain that the device was told last.
        PlaybackStream* m_device_stream { nullptr };
        Optional<PlaybackStream::SourceGain> m_sole_client_gain;
        // The device is started but does not play yet: the silent stream has the mix until the device asks. That is so
        // before the first sound, which the device is started ahead of, and when it stands still though it is not lost.
        bool m_device_is_awaited { false };
        // The clients' clocks go on evenly through each change of the output, and no frame that is heard goes to the silent
        // stream or is passed over. If the device is later than such a frame, neither stream takes anything, and the
        // clocks hold. Only when the device stands still they go on, and the sound is missed.
        bool m_sound_is_missed { false };
        bool m_clocks_hold { false };
        bool m_output_follows_on { false };
        // When the frames that were last taken from the clients have been played.
        i64 m_mixed_until_ns { 0 };
    };

    PlaybackStreamMixer(NonnullRefPtr<MixState>, u32 device_target_latency_ms, DeviceStreamFactory, AK::Duration audibility_smoothing, SilentStreamFactory);

    void open_device_stream();
    void set_device_stream(NonnullRefPtr<PlaybackStream>);
    void device_stream_lost();
    void set_device_error(Error);
    void run_device_ready_callbacks();
    // What becomes of the frames that the device still holds when it stops.
    enum class BufferedFrames : u8 {
        Play,
        Discard,
    };
    void client_became_active();
    // Plays the output the mix asks for while a client is active, and neither otherwise.
    void update_playing_output(BufferedFrames = BufferedFrames::Play);
    void update_device_latency();
    void device_failed_to_resume();
    void device_stalled();
    void client_became_inactive(BufferedFrames = BufferedFrames::Play);
    // The ring ran empty; the drain is done once the device has played what it took, at `played_at_ns`.
    void finish_drain_once_played(MixerClientId, i64 played_at_ns);
    void finish_drain(MixerClientId);
    void group_became_audible(PlaybackGroupId);
    void expire_audibility();
    void report_group_inaudible(PlaybackGroupId);

    NonnullRefPtr<MixState> m_state;
    u32 const m_device_target_latency_ms { 0 };
    DeviceStreamFactory m_device_stream_factory;
    RefPtr<PlaybackStream> m_device_stream;
    Optional<SampleSpecification> m_device_sample_specification;
    Optional<Error> m_device_error;
    Vector<DeviceReadyCallback> m_device_ready_callbacks;
    size_t m_active_client_count { 0 };
    bool m_device_is_playing { false };
    u64 m_device_state_generation { 0 };
    u64 m_device_stalls { 0 };
    SilentStreamFactory m_silent_stream_factory;
    RefPtr<PlaybackStream> m_silent_stream;
    bool m_silent_stream_is_playing { false };
    HashMap<MixerClientId, NonnullRefPtr<Core::Timer>> m_drain_timers;

    AK::Duration const m_audibility_smoothing;
    HashTable<PlaybackGroupId> m_audible_groups;
    // Runs when the earliest audible group's smoothing would pass, which the device need not be playing for.
    RefPtr<Core::Timer> m_audibility_timer;
};

}
