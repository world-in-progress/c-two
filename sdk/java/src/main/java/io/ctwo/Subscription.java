package io.ctwo;

import io.ctwo.internal.NativeCalls;
import io.ctwo.internal.NativeHandle;
import java.time.Duration;
import java.util.Objects;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.function.LongFunction;

/** A topic receiver with independent delivery and subscription lifetimes. */
public final class Subscription<T> implements AutoCloseable {
    private final NativeHandle handle;
    private final String topicName;
    private final long startSeq;
    private final LongFunction<T> decode;
    private final LongFunction<Held<T>> decodeHeld;
    private final AtomicBoolean closeRequested = new AtomicBoolean();

    Subscription(long id, String topicName, LongFunction<T> decode, LongFunction<Held<T>> decodeHeld) {
        handle = new NativeHandle(id);
        this.topicName = topicName;
        this.decode = decode;
        this.decodeHeld = decodeHeld;
        try {
            startSeq = NativeCalls.subscriptionStartSeq(handle.id());
        } catch (RuntimeException | Error failure) {
            handle.close();
            throw failure;
        }
    }

    public String topicName() { return topicName; }
    public long startSeq() { return startSeq; }

    public Delivery<T> nextDelivery() {
        return next(false, decode);
    }

    public Delivery<Held<T>> nextDeliveryHeld() {
        return next(true, decodeHeld);
    }

    private <V> Delivery<V> next(boolean held, LongFunction<V> decoder) {
        long[] item = NativeCalls.topicNext(handle.id(), held);
        try (NativeHandle receiver = new NativeHandle(item[3])) {
            V value = Client.decodeDelivery(item[2], decoder,
                    () -> NativeCalls.topicCheckDeadline(receiver.id()), null);
            return new Delivery<>(item[0], item[1], value);
        }
    }

    public void cancel() { NativeCalls.topicCancel(handle.id()); }

    /** Submit cancellation and observe the terminal receipt for up to 30 seconds. */
    public TopicCloseReceipt closeReceipt() {
        return NativeCalls.topicClose(handle.id(), NativeCalls.CLOSE_DEFAULT, 0);
    }

    public TopicCloseReceipt closeReceipt(Duration timeout) {
        Objects.requireNonNull(timeout);
        if (timeout.isNegative()) {
            throw new IllegalArgumentException("Negative close timeout");
        }
        return NativeCalls.topicClose(handle.id(), timeout.getSeconds(), timeout.getNano());
    }

    /** Submit cancellation and wait without a limit for the terminal receipt. */
    public TopicCloseReceipt closeReceiptUnbounded() {
        return NativeCalls.topicClose(handle.id(), NativeCalls.CLOSE_UNBOUNDED, 0);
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
