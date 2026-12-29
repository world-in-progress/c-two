package io.ctwo.internal;

/** JNI probes available in builds with the test-support feature. */
public final class NativeTestProbes {
    static {
        NativeLibraryLoader.load();
    }

    private NativeTestProbes() {}

    public static native long[] directSlabCounts();
}
