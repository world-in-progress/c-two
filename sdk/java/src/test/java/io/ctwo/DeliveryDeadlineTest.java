package io.ctwo;

import io.ctwo.error.CallDeadlineExceededException;
import io.ctwo.error.SerializationException;
import org.junit.jupiter.api.Test;

import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertSame;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

final class DeliveryDeadlineTest {
    @Test
    void decodeCrossingDeadlineClosesPayloadAndHeldWithoutCancelling() {
        var releases = new AtomicInteger();
        AutoCloseable payload = releases::incrementAndGet;
        var held = new Held<>("held value", releases::incrementAndGet);
        var cancellations = new AtomicInteger();

        for (var owner : new AutoCloseable[] {payload, held}) {
            var expired = new AtomicBoolean();
            var deadline = new CallDeadlineExceededException("deadline exceeded");
            assertSame(deadline, assertThrows(CallDeadlineExceededException.class, () ->
                    Client.decodeDelivery(1, id -> {
                        expired.set(true);
                        return owner;
                    }, () -> {
                        if (expired.get()) {
                            throw deadline;
                        }
                    }, cancellations::incrementAndGet)));
        }

        assertEquals(2, releases.get());
        assertTrue(held.isReleased());
        assertEquals(0, cancellations.get());
    }

    @Test
    void deadlineTakesPrecedenceOverDecodeFailureWithoutCancelling() {
        var deadline = new CallDeadlineExceededException("deadline exceeded");
        var failure = new SerializationException("invalid payload");
        var cancellations = new AtomicInteger();
        assertSame(deadline, assertThrows(CallDeadlineExceededException.class, () ->
                Client.decodeDelivery(1, id -> { throw failure; }, () -> { throw deadline; },
                        cancellations::incrementAndGet)));
        assertEquals(0, cancellations.get());
    }

    @Test
    void decodeFailureWithinDeadlineCancelsTheStream() {
        var failure = new SerializationException("invalid payload");
        var cancellations = new AtomicInteger();
        assertSame(failure, assertThrows(SerializationException.class, () ->
                Client.decodeDelivery(1, id -> { throw failure; }, () -> {}, cancellations::incrementAndGet)));
        assertEquals(1, cancellations.get());
    }
}
