package io.ctwo;

import io.ctwo.internal.NativeCalls;
import io.ctwo.internal.NativeHandle;
import java.time.Duration;
import java.util.Objects;
import java.util.Optional;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.function.LongFunction;

/** A Core server-stream receiver. Each decoded item owns its local bytes. */
public final class ResponseStream<T> implements AutoCloseable {
    private final NativeHandle handle;
    private final LongFunction<T> decode;
    private final LongFunction<Held<T>> decodeHeld;
    private final AtomicBoolean closeRequested = new AtomicBoolean();

    ResponseStream(long id, LongFunction<T> decode, LongFunction<Held<T>> decodeHeld) {
        handle = new NativeHandle(id);
        this.decode = decode;
        this.decodeHeld = decodeHeld;
    }

    public Optional<T> nextItem() {
        return next(false, decode);
    }

    public Optional<Held<T>> nextItemHeld() {
        return next(true, decodeHeld);
    }

    private <V> Optional<V> next(boolean held, LongFunction<V> decoder) {
        long[] next = NativeCalls.streamNext(handle.id(), held);
        if (next == null) {
            return Optional.empty();
        }
        try (NativeHandle receiver = new NativeHandle(next[1])) {
            return Optional.of(Client.decodeDelivery(next[0], decoder,
                    () -> NativeCalls.streamCheckDeadline(receiver.id()),
                    () -> NativeCalls.streamCancel(receiver.id())));
        }
    }

    public void cancel() { NativeCalls.streamCancel(handle.id()); }

    /** Submit cancellation and observe the terminal receipt for up to 30 seconds. */
    public StreamCloseReceipt closeReceipt() {
        return NativeCalls.streamClose(handle.id(), NativeCalls.CLOSE_DEFAULT, 0);
    }

    public StreamCloseReceipt closeReceipt(Duration timeout) {
        Objects.requireNonNull(timeout);
        if (timeout.isNegative()) {
            throw new IllegalArgumentException("Negative close timeout");
        }
        return NativeCalls.streamClose(handle.id(), timeout.getSeconds(), timeout.getNano());
    }

    /** Submit cancellation and wait without a limit for the terminal receipt. */
    public StreamCloseReceipt closeReceiptUnbounded() {
        return NativeCalls.streamClose(handle.id(), NativeCalls.CLOSE_UNBOUNDED, 0);
    }

    @Override
    public void close() {
        if (closeRequested.compareAndSet(false, true)) {
            try (handle) {
                closeReceipt();
            }
        }
    }
}
