package io.ctwo;

import io.ctwo.error.CallDeadlineExceededException;
import io.ctwo.error.SerializationException;
import io.ctwo.generated.GeneratedContractSupport;
import io.ctwo.generated.GeneratedMethod;
import io.ctwo.internal.NativeCalls;
import io.ctwo.internal.PayloadBridge;
import io.fastdb.payload.BuildPolicy;
import io.fastdb.payload.Builder;
import io.fastdb.payload.CompiledSpec;
import io.fastdb.payload.Payload;
import io.fastdb.payload.View;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;

import java.nio.charset.StandardCharsets;
import java.nio.file.Path;
import java.time.Duration;
import java.util.Map;
import java.util.Optional;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;

import static org.junit.jupiter.api.Assertions.assertArrayEquals;
import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertSame;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

@Timeout(35)
final class DeliveryDeadlineTest {
    private static final String SPEC_JSON = """
            {
              "schema": "fastdb.payload.v1",
              "profile": "record.v1",
              "entries": [{"id": "value", "cardinality": "one", "type": {"kind": "bytes"}}],
              "components": []
            }
            """;

    @TempDir
    Path ipcRoot;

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

    @Test
    void concurrentCloseDuringDecodePreservesStreamAndTopicDelivery() throws Exception {
        byte[] expected = "concurrent-close-item".getBytes(StandardCharsets.UTF_8);
        String descriptor;
        try (var stream = DeliveryDeadlineTest.class.getResourceAsStream("/io/ctwo/generated/acceptance.contract.json")) {
            descriptor = new String(stream.readAllBytes(), StandardCharsets.UTF_8);
        }
        ContractRelease release = ContractRelease.fromDescriptorJson(descriptor);
        var runtimeOptions = RuntimeOptions.defaults().withoutRelay();
        if (java.io.File.separatorChar == '/') {
            runtimeOptions = runtimeOptions.withUnixEndpointRoot(ipcRoot);
        }
        var wait = Duration.ofSeconds(10);
        try (CompiledSpec spec = CompiledSpec.compile(SPEC_JSON);
                Builder builder = Builder.create(spec);
                Payload input = builder.entryBegin(0, 1).valueBytes(expected).freeze()
                        .execute(BuildPolicy.ALLOW_STAGING).payload();
                Runtime runtime = Runtime.create(runtimeOptions);
                Host host = runtime.startHost(HostOptions.defaults().withoutRelay()
                        .withServerId("java-decode-close-" + ProcessHandle.current().pid()));
                Registration registration = host.register(GeneratedContractSupport.service(
                        release,
                        "decode-close",
                        Map.of(
                                new GeneratedMethod("ping", null, null), ignored -> null,
                                new GeneratedMethod("echo", spec, spec), payload -> payload),
                        Map.of(new GeneratedMethod("scan", spec, spec), request -> new ServerStream<Payload>() {
                            private boolean emitted;
                            @Override
                            public Payload next() {
                                if (emitted) {
                                    return null;
                                }
                                emitted = true;
                                return request.retain();
                            }
                            @Override
                            public void close() {}
                        })));
                Client client = runtime.connect(
                        release.expectedRoute("decode-close"),
                        ConnectMode.directIpc(host.address()),
                        wait,
                        CallOptions.defaults().withTimeout(wait))) {
            // 1. ResponseStream: close() completes on another thread while decode is in progress.
            var streamEntered = new CountDownLatch(1);
            var streamProceed = new CountDownLatch(1);
            long streamId = NativeCalls.call(
                    client.handleId(), "scan", null, PayloadBridge.encoding(spec, input), true, false);
            var responseStream = new ResponseStream<Payload>(
                    streamId,
                    id -> {
                        streamEntered.countDown();
                        try {
                            assertTrue(streamProceed.await(10, TimeUnit.SECONDS));
                        } catch (InterruptedException e) {
                            Thread.currentThread().interrupt();
                            throw new AssertionError(e);
                        }
                        return PayloadBridge.open(spec, id);
                    },
                    id -> PayloadBridge.held(spec, id));
            var streamDelivery = CompletableFuture.supplyAsync(responseStream::nextItem);
            assertTrue(streamEntered.await(10, TimeUnit.SECONDS));
            responseStream.close();
            streamProceed.countDown();
            Optional<Payload> item = streamDelivery.get(10, TimeUnit.SECONDS);
            assertTrue(item.isPresent());
            try (Payload payload = item.orElseThrow();
                    View entry = payload.entryView(0);
                    View value = entry.at(0)) {
                assertArrayEquals(expected, value.getBytes());
            }

            // 2. Subscription: close() completes on another thread while decode is in progress.
            var topicEntered = new CountDownLatch(1);
            var topicProceed = new CountDownLatch(1);
            long subId = NativeCalls.subscribe(
                    client.handleId(), "ticks", TopicStart.NEXT.ordinal(), LagPolicy.SKIP.ordinal());
            var subscription = new Subscription<Payload>(
                    subId,
                    "ticks",
                    id -> {
                        topicEntered.countDown();
                        try {
                            assertTrue(topicProceed.await(10, TimeUnit.SECONDS));
                        } catch (InterruptedException e) {
                            Thread.currentThread().interrupt();
                            throw new AssertionError(e);
                        }
                        return PayloadBridge.open(spec, id);
                    },
                    id -> PayloadBridge.held(spec, id));
            var topicDelivery = CompletableFuture.supplyAsync(subscription::nextDelivery);
            registration.publisher("ticks", spec).publish(input);
            assertTrue(topicEntered.await(10, TimeUnit.SECONDS));
            subscription.close();
            topicProceed.countDown();
            Delivery<Payload> delivered = topicDelivery.get(10, TimeUnit.SECONDS);
            try (Payload payload = delivered.value();
                    View entry = payload.entryView(0);
                    View value = entry.at(0)) {
                assertArrayEquals(expected, value.getBytes());
            }
        }
    }
}
