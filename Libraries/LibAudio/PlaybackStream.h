/*
 * Copyright (c) 2023-2025, Gregory Bertilson <gregory@ladybird.org>
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/AtomicRefCounted.h>
#include <AK/Function.h>
#include <AK/Time.h>
#include <LibAudio/Export.h>
#include <LibAudio/Forward.h>
#include <LibAudio/SampleSpecification.h>
#include <LibCore/Forward.h>
#include <LibCore/Promise.h>
#include <LibCore/ThreadedPromise.h>

namespace Audio {

enum class OutputState {
    Playing,
    Suspended,
};

// This class implements high-level audio playback behavior. It is primarily intended as an abstract cross-platform
// interface to be used by Ladybird (and its dependent libraries) for playback.
//
// The interface is designed to be simple and robust. All control functions can be called safely from any thread.
class AUDIO_API PlaybackStream : public AtomicRefCounted<PlaybackStream> {
public:
    using CreatePromise = Core::Promise<NonnullRefPtr<PlaybackStream>>;
    using AudioDataRequestCallback = Function<ReadonlySpan<float>(Span<float> buffer, MonotonicTime buffer_starts_playing_at)>;

    virtual SampleSpecification sample_specification() const = 0;
    // Describes where the stream plays, for people diagnosing playback.
    virtual StringView name() const = 0;

    virtual ~PlaybackStream() = default;

    // Resume playback from the suspended state, requesting new data for audio buffers as soon as possible.
    virtual NonnullRefPtr<Core::ThreadedPromise<void>> resume() = 0;
    // Completes playback of any buffered audio data and then suspends playback and buffering.
    virtual NonnullRefPtr<Core::ThreadedPromise<void>> drain_buffer_and_suspend() = 0;
    // Drops any buffered audio data and then suspends playback and buffering. This can used be to stop playback
    // as soon as possible instead of waiting for remaining audio to play.
    virtual NonnullRefPtr<Core::ThreadedPromise<void>> discard_buffer_and_suspend() = 0;

    // Notifies the stream that the data request callback may be able to provide data now. This is used to
    // wake playback streams that have stopped requesting data due to an underrun.
    virtual void notify_data_available() = 0;

    virtual NonnullRefPtr<Core::ThreadedPromise<void>> set_volume(double volume) = 0;

    // The latency that suits whoever plays through this stream now. A stream may ask for longer buffers at a time
    // while it is long, and follows a change without a gap.
    virtual void set_target_latency([[maybe_unused]] u32 milliseconds) { }

    // One sound among those that a stream plays, and the linear gain that it is given.
    struct SourceGain {
        u32 source { 0 };
        float gain { 0 };
        bool operator==(SourceGain const&) const = default;
    };
    // Called by the data request callback: the buffer that it returns holds this one sound, whose samples have this
    // gain already, or if empty, silence or several sounds.
    virtual void set_buffer_gain(Optional<SourceGain>) { }
    // That sound is to be heard at this gain from now on. The buffers that are requested next have it already; a stream
    // that has asked for much sound ahead may correct what it holds. Never waits.
    virtual void set_queued_gain(SourceGain) { }

    // Set on the creating thread, where the callback runs each time that the device stops taking sound without being lost.
    // The stream drops what it holds and asks for nothing until the device takes sound again; its next request is the
    // word that it does. Streams that cannot tell never call it.
    virtual void set_on_output_stalled(Function<void()>) { }

    // Unlike the control functions, this must be called on the creating thread, where the callback runs once when the
    // output device can no longer play this stream. Streams whose device is never lost may drop it.
    virtual void set_on_output_lost(Function<void()>) = 0;
};

}
