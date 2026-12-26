/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <AK/Math.h>
#include <AK/Time.h>
#include <AK/Vector.h>
#include <AudioServer/PlaybackStreamMixer.h>
#include <LibCore/EventLoop.h>
#include <LibCore/Timer.h>

namespace Audio {

NonnullRefPtr<PlaybackStreamMixer> PlaybackStreamMixer::create(Core::EventLoop& control_loop, u32 target_latency_ms, DeviceStreamFactory factory, AK::Duration audibility_smoothing, SilentStreamFactory silent_stream_factory, AK::Duration silence_before_releasing_device)
{
    auto state = make_ref_counted<MixState>(control_loop, silence_before_releasing_device);
    auto mixer = adopt_ref(*new PlaybackStreamMixer(state, target_latency_ms, move(factory), audibility_smoothing, move(silent_stream_factory)));
    state->m_mixer = mixer.ptr();
    mixer->open_device_stream();
    return mixer;
}

PlaybackStreamMixer::PlaybackStreamMixer(NonnullRefPtr<MixState> state, u32 device_target_latency_ms, DeviceStreamFactory factory, AK::Duration audibility_smoothing, SilentStreamFactory silent_stream_factory)
    : m_state(move(state))
    , m_device_target_latency_ms(device_target_latency_ms)
    , m_device_stream_factory(move(factory))
    , m_silent_stream_factory(move(silent_stream_factory))
    , m_audibility_smoothing(audibility_smoothing)
    , m_audibility_timer(Core::Timer::create_single_shot(AK::Duration::zero(), [this] { expire_audibility(); }))
{
}

PlaybackStreamMixer::~PlaybackStreamMixer()
{
    m_state->m_mixer = nullptr;
    {
        MutexLocker locker(m_state->m_mutex);
        m_state->m_device_stream = nullptr;
    }
    if (m_device_stream) {
        m_device_stream->set_on_output_stalled(nullptr);
        m_device_stream->set_on_output_lost(nullptr);
    }
}

void PlaybackStreamMixer::open_device_stream()
{
    auto promise = m_device_stream_factory(OutputState::Suspended, m_device_target_latency_ms, [state = m_state](Span<float> buffer, MonotonicTime buffer_starts_playing_at) {
        return state->mix_into(buffer, buffer_starts_playing_at, Output::Device);
    });
    promise->when_resolved([state = m_state](NonnullRefPtr<PlaybackStream>& stream) {
        if (state->m_mixer)
            state->m_mixer->set_device_stream(stream);
    });
    promise->when_rejected([state = m_state](Error& error) {
        if (state->m_mixer)
            state->m_mixer->set_device_error(move(error));
    });
}

void PlaybackStreamMixer::set_device_stream(NonnullRefPtr<PlaybackStream> stream)
{
    m_device_sample_specification = stream->sample_specification();
    stream->set_on_output_lost([state = m_state] {
        if (state->m_mixer)
            state->m_mixer->device_stream_lost();
    });
    stream->set_on_output_stalled([state = m_state] {
        if (state->m_mixer)
            state->m_mixer->device_stalled();
    });
    m_device_stream = move(stream);
    if (m_silent_stream_factory) {
        m_silent_stream = m_silent_stream_factory(*m_device_sample_specification, [state = m_state](Span<float> buffer, MonotonicTime buffer_starts_playing_at) {
            return state->mix_into(buffer, buffer_starts_playing_at, Output::Silent);
        });
    }
    {
        MutexLocker locker(m_state->m_mutex);
        m_state->m_has_silent_stream = m_silent_stream;
        m_state->m_device_is_unusable = false;
        m_state->device_is_no_longer_awaited();
        m_state->m_device_stream = m_device_stream.ptr();
        m_state->m_sole_client_gain = {};
        // The device only becomes the output once a mix has been found to be audible.
        m_state->m_output = m_silent_stream ? Output::Silent : Output::Device;
        m_state->m_sample_rate = m_device_sample_specification->sample_rate();
        m_state->m_channel_count = m_device_sample_specification->channel_count();
    }
    run_device_ready_callbacks();
}

void PlaybackStreamMixer::device_stream_lost()
{
    {
        MutexLocker locker(m_state->m_mutex);
        m_state->m_device_stream = nullptr;
    }
    m_device_stream = nullptr;
    m_silent_stream = nullptr;
    m_device_sample_specification.clear();
    m_device_is_playing = false;
    m_silent_stream_is_playing = false;
    m_active_client_count = 0;
    m_drain_timers.clear();

    Vector<Function<void()>> settled_drains;
    {
        MutexLocker locker(m_state->m_mutex);
        for (auto& [id, client] : m_state->m_clients) {
            if (client.on_drained)
                settled_drains.append(move(client.on_drained));
        }
        m_state->m_clients.clear();
        m_state->m_group_mixes.clear();
    }
    report_every_group_inaudible();

    open_device_stream();
    for (auto& on_drained : settled_drains)
        on_drained();
    if (on_device_lost)
        on_device_lost();
}

void PlaybackStreamMixer::set_device_error(Error error)
{
    m_device_error = move(error);
    run_device_ready_callbacks();
}

void PlaybackStreamMixer::when_device_ready(DeviceReadyCallback callback)
{
    m_device_ready_callbacks.append(move(callback));
    run_device_ready_callbacks();
}

void PlaybackStreamMixer::run_device_ready_callbacks()
{
    if (!m_device_sample_specification.has_value() && !m_device_error.has_value())
        return;
    auto callbacks = move(m_device_ready_callbacks);
    for (auto& callback : callbacks) {
        if (m_device_error.has_value())
            callback(ErrorOr<SampleSpecification>(Error::copy(m_device_error.value())));
        else
            callback(ErrorOr<SampleSpecification>(m_device_sample_specification.value()));
    }
}

void PlaybackStreamMixer::add_client(MixerClientId id, SharedAudioFrameRing ring, float gain, Optional<PlaybackGroupId> group, u32 target_latency_ms)
{
    VERIFY(m_device_sample_specification.has_value());
    VERIFY(ring.sample_rate() == m_device_sample_specification->sample_rate());
    VERIFY(ring.channel_count() == m_device_sample_specification->channel_count());

    MutexLocker locker(m_state->m_mutex);
    auto result = m_state->m_clients.set(id, Client { .ring = move(ring), .gain = gain, .group = group, .target_latency_ms = target_latency_ms, .state = ClientState::Suspended, .on_drained = nullptr });
    VERIFY(result == HashSetResult::InsertedNewEntry);
}

void PlaybackStreamMixer::set_client_group(MixerClientId id, Optional<PlaybackGroupId> group)
{
    MutexLocker locker(m_state->m_mutex);
    if (auto client = m_state->m_clients.get(id); client.has_value())
        client->group = group;
    m_state->gain_may_have_changed();
}

void PlaybackStreamMixer::set_group_authorization(PlaybackGroupId group, PlaybackGroupAuthorization authorization)
{
    {
        MutexLocker locker(m_state->m_mutex);
        switch (authorization) {
        case PlaybackGroupAuthorization::Authorized:
            m_state->m_authorized_groups.set(group);
            m_state->gain_may_have_changed();
            return;
        case PlaybackGroupAuthorization::Unauthorized:
            m_state->m_authorized_groups.remove(group);
            m_state->m_group_mixes.remove(group);
            m_state->m_audible_until_ns.remove(group);
            m_state->gain_may_have_changed();
            break;
        }
    }
    report_group_inaudible(group);
}

void PlaybackStreamMixer::set_group_mute_state(PlaybackGroupId group, PlaybackGroupMuteState mute_state)
{
    MutexLocker locker(m_state->m_mutex);
    switch (mute_state) {
    case PlaybackGroupMuteState::Muted:
        m_state->m_muted_groups.set(group);
        break;
    case PlaybackGroupMuteState::Unmuted:
        m_state->m_muted_groups.remove(group);
        break;
    }
    m_state->gain_may_have_changed();
}

void PlaybackStreamMixer::group_became_audible(PlaybackGroupId group)
{
    {
        // The group may have been revoked since it was heard.
        MutexLocker locker(m_state->m_mutex);
        if (!m_state->m_audible_until_ns.contains(group))
            return;
    }
    if (m_audible_groups.set(group) != HashSetResult::InsertedNewEntry)
        return;
    if (on_group_audibility_changed)
        on_group_audibility_changed(group, Audibility::Audible);
    expire_audibility();
}

void PlaybackStreamMixer::expire_audibility()
{
    auto now_ns = MonotonicTime::now().nanoseconds();
    auto smoothing_ns = m_audibility_smoothing.to_nanoseconds();
    Vector<PlaybackGroupId> expired_groups;
    Optional<i64> next_expiry_ns;
    {
        MutexLocker locker(m_state->m_mutex);
        m_state->m_audible_until_ns.remove_all_matching([&](PlaybackGroupId group, i64 audible_until_ns) {
            auto expiry_ns = audible_until_ns + smoothing_ns;
            if (expiry_ns <= now_ns) {
                expired_groups.append(group);
                return true;
            }
            next_expiry_ns = min(next_expiry_ns.value_or(expiry_ns), expiry_ns);
            return false;
        });
    }
    for (auto group : expired_groups)
        report_group_inaudible(group);
    if (next_expiry_ns.has_value())
        m_audibility_timer->restart(AK::Duration::from_nanoseconds(*next_expiry_ns - now_ns));
}

void PlaybackStreamMixer::report_group_inaudible(PlaybackGroupId group)
{
    if (m_audible_groups.remove(group) && on_group_audibility_changed)
        on_group_audibility_changed(group, Audibility::Inaudible);
}

void PlaybackStreamMixer::report_every_group_inaudible()
{
    {
        MutexLocker locker(m_state->m_mutex);
        m_state->m_audible_until_ns.clear();
    }
    m_audibility_timer->stop();
    for (auto group : exchange(m_audible_groups, {})) {
        if (on_group_audibility_changed)
            on_group_audibility_changed(group, Audibility::Inaudible);
    }
}

void PlaybackStreamMixer::remove_client(MixerClientId id)
{
    bool was_active = false;
    Function<void()> cancelled_drain;
    {
        MutexLocker locker(m_state->m_mutex);
        auto client = m_state->m_clients.take(id);
        if (!client.has_value())
            return;
        was_active = client->state != ClientState::Suspended;
        cancelled_drain = move(client->on_drained);
    }
    if (was_active)
        client_became_inactive();
    if (cancelled_drain)
        cancelled_drain();
}

void PlaybackStreamMixer::resume_client(MixerClientId id)
{
    bool became_active = false;
    Function<void()> cancelled_drain;
    {
        MutexLocker locker(m_state->m_mutex);
        auto client = m_state->m_clients.get(id);
        if (!client.has_value())
            return;
        became_active = client->state == ClientState::Suspended;
        client->state = ClientState::Playing;
        cancelled_drain = move(client->on_drained);
    }
    if (became_active)
        client_became_active();
    if (cancelled_drain)
        cancelled_drain();
}

void PlaybackStreamMixer::drain_client(MixerClientId id, Function<void()> on_drained)
{
    {
        MutexLocker locker(m_state->m_mutex);
        auto client = m_state->m_clients.get(id);
        if (!client.has_value())
            return;
        if (client->state != ClientState::Suspended) {
            if (client->state == ClientState::Playing)
                client->state = ClientState::Draining;
            if (client->on_drained) {
                client->on_drained = [previous = move(client->on_drained), on_drained = move(on_drained)]() mutable {
                    previous();
                    on_drained();
                };
            } else {
                client->on_drained = move(on_drained);
            }
            return;
        }
    }
    on_drained();
}

void PlaybackStreamMixer::discard_client(MixerClientId id)
{
    bool was_active = false;
    Function<void()> cancelled_drain;
    {
        MutexLocker locker(m_state->m_mutex);
        auto client = m_state->m_clients.get(id);
        if (!client.has_value())
            return;
        was_active = client->state != ClientState::Suspended;
        client->ring.discard_all();
        client->unheard_frames = 0;
        client->ring.publish_consumption(MonotonicTime::now().nanoseconds(), false);
        client->state = ClientState::Suspended;
        cancelled_drain = move(client->on_drained);
    }
    // Every other client has played out, so what the device holds is this one's.
    if (was_active)
        client_became_inactive(BufferedFrames::Discard);
    if (cancelled_drain)
        cancelled_drain();
}

void PlaybackStreamMixer::set_client_gain(MixerClientId id, float gain)
{
    MutexLocker locker(m_state->m_mutex);
    if (auto client = m_state->m_clients.get(id); client.has_value())
        client->gain = gain;
    m_state->gain_may_have_changed();
}

bool PlaybackStreamMixer::has_clients() const
{
    MutexLocker locker(m_state->m_mutex);
    return !m_state->m_clients.is_empty();
}

void PlaybackStreamMixer::client_became_active()
{
    m_active_client_count++;
    update_device_latency();
    if (m_active_client_count != 1)
        return;
    {
        // The silent stream takes the mix until it is found to be audible, so that the device is never played for
        // clients that are not heard.
        MutexLocker locker(m_state->m_mutex);
        if (m_state->m_has_silent_stream) {
            // A device that failed to play gets another chance each time playback starts.
            m_state->m_device_is_unusable = false;
            m_state->device_is_no_longer_awaited();
            m_state->m_output = Output::Silent;
        }
    }
    update_playing_output();
}

void PlaybackStreamMixer::client_became_inactive(BufferedFrames buffered_frames)
{
    VERIFY(m_active_client_count > 0);
    m_active_client_count--;
    if (m_active_client_count == 0)
        update_playing_output(buffered_frames);
    else
        update_device_latency();
}

void PlaybackStreamMixer::update_device_latency()
{
    if (!m_device_stream)
        return;
    Optional<u32> shortest_latency_ms;
    {
        MutexLocker locker(m_state->m_mutex);
        for (auto const& [id, client] : m_state->m_clients) {
            if (client.state != ClientState::Suspended)
                shortest_latency_ms = min(shortest_latency_ms.value_or(client.target_latency_ms), client.target_latency_ms);
        }
    }
    if (shortest_latency_ms.has_value())
        m_device_stream->set_target_latency(*shortest_latency_ms);
}

void PlaybackStreamMixer::update_playing_output(BufferedFrames buffered_frames)
{
    if (!m_device_stream)
        return;
    Output output;
    bool device_is_awaited;
    {
        MutexLocker locker(m_state->m_mutex);
        output = m_state->m_output;
        device_is_awaited = m_state->m_device_is_awaited;
    }
    auto device_should_play = m_active_client_count > 0 && (output == Output::Device || device_is_awaited);
    auto silent_stream_should_play = m_active_client_count > 0 && output == Output::Silent;

    // A ThreadedPromise resolved on the device thread spins until it has a rejection handler.
    if (m_silent_stream && m_silent_stream_is_playing != silent_stream_should_play) {
        m_silent_stream_is_playing = silent_stream_should_play;
        auto promise = silent_stream_should_play ? m_silent_stream->resume() : m_silent_stream->drain_buffer_and_suspend();
        promise->when_rejected([](Error&& error) {
            warnln("Unexpected error while changing the state of the mixer's silent stream: {}", error);
        });
        // A callback that was given nothing while the device had the mix must not leave the stream waiting for data.
        if (silent_stream_should_play)
            m_silent_stream->notify_data_available();
    }
    if (m_device_is_playing == device_should_play)
        return;
    m_device_is_playing = device_should_play;
    // A resume that fails after the device has been suspended or resumed again says nothing about the device now.
    auto generation = ++m_device_state_generation;
    if (!device_should_play) {
        auto promise = buffered_frames == BufferedFrames::Discard ? m_device_stream->discard_buffer_and_suspend() : m_device_stream->drain_buffer_and_suspend();
        promise->when_rejected([](Error&& error) {
            warnln("Unexpected error while suspending the mixer's device stream: {}", error);
        });
        return;
    }
    m_device_stream->resume()->when_rejected([state = m_state, stream = m_device_stream, generation](Error&& error) {
        warnln("Unexpected error while resuming the mixer's device stream: {}", error);
        state->m_control_loop.deferred_invoke([state, stream, generation] {
            if (state->m_mixer && state->m_mixer->m_device_stream == stream && state->m_mixer->m_device_state_generation == generation)
                state->m_mixer->device_failed_to_resume();
        });
    });
}

void PlaybackStreamMixer::device_failed_to_resume()
{
    // A device that cannot play would leave the clients' clocks stopped, so the silent stream takes over for good.
    {
        MutexLocker locker(m_state->m_mutex);
        if (!m_state->m_has_silent_stream)
            return;
        m_state->m_device_is_unusable = true;
        m_state->device_is_no_longer_awaited();
        m_state->m_output = Output::Silent;
    }
    update_playing_output();
}

void PlaybackStreamMixer::device_stalled()
{
    {
        MutexLocker locker(m_state->m_mutex);
        // The silent stream may have the mix for that already.
        if (!m_state->m_has_silent_stream || !m_device_is_playing || m_state->m_sound_is_missed)
            return;
        // One that has stalled stays started, or it could not go on. What would be heard until then is not waited for.
        m_state->m_device_is_awaited = true;
        m_state->m_sound_is_missed = true;
        m_state->m_output_follows_on = m_state->m_output == Output::Device;
        m_state->m_output = Output::Silent;
        m_state->m_sole_client_gain = {};
    }
    // Told at each power of two.
    if (is_power_of_two(++m_device_stalls))
        warnln("AUDIO OUTPUT STANDS STILL N={}: what plays goes on without its sound until the device does", m_device_stalls);
    update_playing_output();
}

void PlaybackStreamMixer::finish_drain_once_played(MixerClientId id, i64 played_at_ns)
{
    auto remaining = AK::Duration::from_nanoseconds(played_at_ns - MonotonicTime::now().nanoseconds());
    if (remaining <= AK::Duration::zero()) {
        finish_drain(id);
        return;
    }
    auto timer = Core::Timer::create_single_shot(remaining, [this, id] {
        m_drain_timers.remove(id);
        finish_drain(id);
    });
    timer->start();
    m_drain_timers.set(id, move(timer));
}

void PlaybackStreamMixer::finish_drain(MixerClientId id)
{
    Function<void()> on_drained;
    {
        MutexLocker locker(m_state->m_mutex);
        auto client = m_state->m_clients.get(id);
        if (!client.has_value() || client->state != ClientState::Drained)
            return;
        client->state = ClientState::Suspended;
        on_drained = move(client->on_drained);
    }
    client_became_inactive();
    if (on_drained)
        on_drained();
}

float PlaybackStreamMixer::MixState::heard_gain(Client const& client) const
{
    if (!client.group.has_value() || !m_authorized_groups.contains(*client.group) || m_muted_groups.contains(*client.group))
        return 0;
    return client.gain;
}

void PlaybackStreamMixer::MixState::gain_may_have_changed()
{
    if (!m_sole_client_gain.has_value() || !m_device_stream)
        return;
    for (auto const& [id, client] : m_clients) {
        if (static_cast<u32>(id) != m_sole_client_gain->source)
            continue;
        auto gain = heard_gain(client);
        if (gain == m_sole_client_gain->gain)
            return;
        m_sole_client_gain->gain = gain;
        m_device_stream->set_queued_gain(*m_sole_client_gain);
        return;
    }
}

void PlaybackStreamMixer::MixState::playing_output_changed()
{
    m_control_loop.deferred_invoke([self = NonnullRefPtr(*this)] {
        if (self->m_mixer)
            self->m_mixer->update_playing_output();
    });
}

void PlaybackStreamMixer::MixState::device_is_no_longer_awaited()
{
    m_device_is_awaited = false;
    m_sound_is_missed = false;
    m_clocks_hold = false;
    m_output_follows_on = false;
}

PlaybackStreamMixer::MixState::NextSound PlaybackStreamMixer::MixState::find_next_sound()
{
    NextSound next;
    for (auto& [id, client] : m_clients) {
        auto gain = heard_gain(client);
        if (gain == 0 || !takes_frames(client))
            continue;
        ++next.client_count;
        if (exchange(client.unheard_at_gain, gain) != gain)
            client.unheard_frames = 0;
        auto frames_before = client.ring.frames_before_magnitude(AUDIBLE_PEAK, gain, client.unheard_frames);
        client.unheard_frames = frames_before.value_or(client.ring.frames_available());
        if (frames_before.has_value())
            next.frames_before = min(next.frames_before.value_or(*frames_before), *frames_before);
    }
    return next;
}

size_t PlaybackStreamMixer::MixState::follow_on(Span<float> buffer, MonotonicTime buffer_starts_playing_at)
{
    auto const buffer_frames = static_cast<i64>(buffer.size() / m_channel_count);
    auto missed_frames = AK::Duration::from_nanoseconds(buffer_starts_playing_at.nanoseconds() - m_mixed_until_ns).to_time_units(1, m_sample_rate);
    if (missed_frames < 0) {
        auto played_frames = min(-missed_frames, buffer_frames);
        m_output_follows_on = played_frames == buffer_frames;
        return static_cast<size_t>(played_frames) * m_channel_count;
    }
    m_output_follows_on = false;
    auto frames_to_skip = static_cast<size_t>(missed_frames);
    // The clocks wait for a sound that the output comes too late for.
    if (exchange(m_clocks_hold, false) || !m_sound_is_missed)
        frames_to_skip = min(frames_to_skip, find_next_sound().frames_before.value_or(frames_to_skip));
    for (auto& [id, client] : m_clients) {
        if (takes_frames(client))
            client.take(frames_to_skip);
    }
    if (m_output == Output::Device)
        m_sound_is_missed = false;
    return 0;
}

ReadonlySpan<float> PlaybackStreamMixer::MixState::mix_into(Span<float> output_buffer, MonotonicTime buffer_starts_playing_at, Output output)
{
    output_buffer.fill(0);
    auto buffer = output_buffer;
    bool output_changed = false;
    struct DrainedClient {
        MixerClientId id;
        i64 played_at_ns;
    };
    Vector<DrainedClient, 4> drained_clients;
    Vector<PlaybackGroupId, 4> newly_audible_groups;
    {
        MutexLocker locker(m_mutex);
        if (output == Output::Device && m_device_is_awaited) {
            // It asks, so it plays.
            m_device_is_awaited = false;
            m_output_follows_on = true;
            m_output = Output::Device;
            m_output_audible_until_ns = buffer_starts_playing_at.nanoseconds();
            output_changed = true;
        }
        if (output != m_output)
            return output == Output::Device ? output_buffer : output_buffer.trim(0);

        auto output_starts_playing_at_ns = buffer_starts_playing_at.nanoseconds();
        if (m_output_follows_on) {
            auto played_samples = follow_on(buffer, buffer_starts_playing_at);
            buffer = buffer.slice(played_samples);
            buffer_starts_playing_at += AK::Duration::from_time_units(static_cast<i64>(played_samples / m_channel_count), 1, m_sample_rate);
            if (buffer.is_empty()) {
                if (output == Output::Device && m_device_stream)
                    m_device_stream->set_buffer_gain({});
                if (output_changed)
                    playing_output_changed();
                return output_buffer;
            }
        }
        auto const starts_at_ns = buffer_starts_playing_at.nanoseconds();
        m_mixed_until_ns = (buffer_starts_playing_at + AK::Duration::from_time_units(static_cast<i64>(buffer.size() / m_channel_count), 1, m_sample_rate)).nanoseconds();

        // The clients keep their frames until the output is known, as the silent stream takes none that is heard.
        struct MixedClient {
            MixerClientId id;
            Client* client;
            size_t frames;
        };
        Vector<MixedClient, 8> mixed_clients;

        for (auto& [group, group_mix] : m_group_mixes)
            group_mix.has_samples = false;

        for (auto& [id, client] : m_clients) {
            if (client.state == ClientState::Suspended || client.state == ClientState::Drained)
                continue;
            size_t frames = 0;
            if (client.group.has_value() && m_authorized_groups.contains(*client.group)) {
                auto& group_mix = m_group_mixes.ensure(*client.group);
                if (!group_mix.has_samples) {
                    group_mix.samples.resize(buffer.size());
                    group_mix.samples.span().fill(0);
                    group_mix.has_samples = true;
                }
                frames = client.ring.mix_next_into(group_mix.samples, client.gain);
            } else {
                frames = min(client.ring.frames_available(), buffer.size() / client.ring.channel_count());
            }
            mixed_clients.append({ id, &client, frames });
        }

        if (output == Output::Device && m_device_stream) {
            size_t heard_clients = 0;
            Optional<PlaybackStream::SourceGain> sole_client_gain;
            for (auto const& mixed : mixed_clients) {
                if (mixed.frames == 0)
                    continue;
                auto gain = heard_gain(*mixed.client);
                if (gain == 0)
                    continue;
                ++heard_clients;
                sole_client_gain = PlaybackStream::SourceGain { static_cast<u32>(mixed.id), gain };
            }
            if (heard_clients != 1)
                sole_client_gain = {};
            m_device_stream->set_buffer_gain(sole_client_gain);
            // A client that has fallen silent may be heard again while the device still holds its sound.
            if (heard_clients != 0)
                m_sole_client_gain = sole_client_gain;
        }

        // A group is heard unless it is muted, and measured either way.
        bool an_unmuted_group_is_audible = false;
        for (auto& [group, group_mix] : m_group_mixes) {
            if (!group_mix.has_samples)
                continue;
            auto samples = group_mix.samples.span();
            group_mix.peak = 0;
            for (auto sample : samples)
                group_mix.peak = max(group_mix.peak, fabsf(sample));
            if (m_muted_groups.contains(group))
                continue;
            for (size_t i = 0; i < buffer.size(); ++i)
                buffer[i] += samples[i];
            if (group_mix.peak >= AUDIBLE_PEAK)
                an_unmuted_group_is_audible = true;
        }

        // Unmuted groups too quiet to be audible on their own are all audible while what they play together is, so
        // that sound split between groups is still noticed.
        float output_peak = 0;
        for (auto sample : buffer)
            output_peak = max(output_peak, fabsf(sample));
        auto quiet_groups_are_audible_together = !an_unmuted_group_is_audible && output_peak >= AUDIBLE_PEAK;

        for (auto& [group, group_mix] : m_group_mixes) {
            if (!group_mix.has_samples)
                continue;
            auto is_audible = group_mix.peak >= AUDIBLE_PEAK
                || (quiet_groups_are_audible_together && group_mix.peak > 0 && !m_muted_groups.contains(group));
            if (is_audible && m_audible_until_ns.set(group, buffer_starts_playing_at.nanoseconds()) == HashSetResult::InsertedNewEntry)
                newly_audible_groups.append(group);
        }

        // The mix is clipped to the [-1, 1] that devices play, rather than leaving sound beyond it to each platform.
        for (auto& sample : buffer)
            sample = clamp(sample, -1.0f, 1.0f);

        if (m_has_silent_stream) {
            // Groups that are audible on their own may still cancel each other out.
            auto mix_is_audible = output_peak >= AUDIBLE_PEAK;
            if (mix_is_audible)
                m_output_audible_until_ns = output_starts_playing_at_ns;
            auto device_may_be_started = !m_device_is_unusable && !m_sound_is_missed;
            if (output == Output::Silent && device_may_be_started && mix_is_audible) {
                // The device plays this, so that no sound is lost. If it is not there by then, the clocks hold.
                m_device_is_awaited = true;
                m_clocks_hold = true;
                m_output = Output::Device;
                output_changed = true;
                m_mixed_until_ns = starts_at_ns;
                for (auto& mixed : mixed_clients) {
                    mixed.frames = 0;
                    mixed.client->played_at_ns = starts_at_ns;
                }
            } else if (output == Output::Device && !mix_is_audible && output_starts_playing_at_ns - m_output_audible_until_ns >= m_silence_before_releasing_device_ns) {
                m_output = Output::Silent;
                m_output_follows_on = true;
                output_changed = true;
            }
        }

        for (auto& mixed : mixed_clients) {
            auto& client = *mixed.client;
            client.take(mixed.frames);
            if (mixed.frames > 0)
                client.played_at_ns = starts_at_ns + AK::Duration::from_time_units(static_cast<i64>(mixed.frames), 1, client.ring.sample_rate()).to_nanoseconds();
            if (!m_clocks_hold && client.state == ClientState::Draining && client.ring.frames_available() == 0) {
                client.state = ClientState::Drained;
                drained_clients.append({ .id = mixed.id, .played_at_ns = client.played_at_ns });
            }
            client.ring.publish_consumption(client.played_at_ns, client.state == ClientState::Playing && mixed.frames > 0);
        }

        if (m_output == Output::Silent && m_has_silent_stream && !m_device_is_unusable && !m_device_is_awaited) {
            // The clients are asked for their sound well ahead, so that the device has time to start. What several of
            // them play together is known only once it is mixed.
            if (auto next = find_next_sound(); next.client_count == 1 && next.frames_before.has_value()) {
                m_device_is_awaited = true;
                output_changed = true;
            }
        }
        if (m_clocks_hold && output == Output::Silent)
            output_buffer = output_buffer.trim(0);
    }
    if (output_changed)
        playing_output_changed();
    for (auto drained : drained_clients) {
        m_control_loop.deferred_invoke([self = NonnullRefPtr(*this), drained] {
            if (self->m_mixer)
                self->m_mixer->finish_drain_once_played(drained.id, drained.played_at_ns);
        });
    }
    for (auto group : newly_audible_groups) {
        m_control_loop.deferred_invoke([self = NonnullRefPtr(*this), group] {
            if (self->m_mixer)
                self->m_mixer->group_became_audible(group);
        });
    }
    return output_buffer;
}

}
