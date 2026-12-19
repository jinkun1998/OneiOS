// SPDX-License-Identifier: MIT
// The display helper's Java half: a root, framework-independent SurfaceControl layer on the built-in
// display (the pattern of the OneOS fork's OneOSBootStatus, which draws while system_server is down).
// Run by app_process through bin/oneios-display; only surfaceflinger has to be running.
// Every android.* class is reached by reflection, so this compiles with a JDK alone and a method a
// release renamed is a fallback here, not a build error. The socket, the mapped frame and the copy
// into the layer's buffers are native (src/jni.rs).

import java.lang.reflect.Method;
import java.util.ArrayList;
import java.util.List;

public final class OneiOSDisplay {
    private static native long nOpen(String socket, int waitMs);
    private static native boolean nHello(long handle, int width, int height, int hz, boolean direct);
    private static native int[] nInfo(long handle);                    // width, height, stride, format
    private static native int[] nFit(int sw, int sh, int dw, int dh);  // x, y, w, h
    private static native int[] nBuffer(int frameFormat);              // buffer format, dataspace
    private static native int nHinge(long handle);                      // 1 folded, 0 unfolded, -1 unknown
    // ready: SESSION/ready with --session (the first post waits for it: src/xhd/mod.rs hold_first), null with --socket
    private static native int nRun(long handle, Object surface, Object layer, int format, int dataspace, String ready);
    private static native void nClose(long handle);
    private static native void nTakeoverServices();

    private static final int RGBA_8888 = 1, RGBX_8888 = 2, BGRA_8888 = 5, RGBA_FP16 = 22;
    private static final int FRAME_BGRX = 1, FRAME_RGBA16F = 2;        // the hello's formats (src/xhd/mod.rs)
    // --dataspace's names and values (ADataSpace; src/xhd/mod.rs). -1: the frame format's own (auto).
    private static final String[] DATASPACE_NAMES = {"auto", "unknown", "srgb", "p3", "scrgb", "scrgb-linear"};
    private static final int[] DATASPACES = {-1, 0, 142671872, 143261696, 411107328, 406913024};
    private static final int TOP = Integer.MAX_VALUE - 1;
    private static final int POWER_MODE_OFF = 0;
    private static final int POWER_MODE_NORMAL = 2;
    private static Class<?> SC, TX;

    private static void log(String line) { System.err.println("oneios-display: " + line); }

    /** run()'s answer when xnuhost closed the socket without asking this helper to stop. */
    static final int CLOSED = 6;
    /** nRun's answer when xnuhost reported that the foldable's hinge moved. */
    static final int HINGE = 2;
    /** nRun's answer when the guest frame dimensions changed (dual-display scanout switch). */
    static final int RESIZE = 3;
    /** As many reconnections as xnuhost restarts the guest in place (XNUHOST_RESTARTS, session.rs guest_restart). */
    static final int RECONNECTS = 8;

    private static final class Panel {
        int width, height, hz, stack;
        long id;
        Object token;
    }

    /** A panel-sized black layer, allocated before the first hinge so switching allocates no display buffer. */
    private static final class Background {
        final Panel panel;
        final Object layer, queue, surface;

        Background(Panel panel, Object layer, Object queue, Object surface) {
            this.panel = panel;
            this.layer = layer;
            this.queue = queue;
            this.surface = surface;
        }
    }

    public static void main(String[] args) {
        int code;
        try {
            // A guest restart in place (iOS restarting itself, or its kernel starting the Data store over for a new
            // seed: the first boot of every new image) re-execs xnuhost, which closes this socket and makes it again.
            // The helper connects again instead of leaving: before 2026-11-25 it left, xnuhost found "no helper
            // connected within 10 s", and iOS ran on with nothing showing it (phone, v0.1.30, a new 27.2.1 image).
            // The return to One UI kills this process (oneios_return.sh); without that, nOpen's wait ends it.
            code = run(args);
            for (int again = 1; code == CLOSED && again <= RECONNECTS; again++) {
                log("xnuhost closed the socket without a stop: connecting again (" + again + " of " + RECONNECTS + "; a guest restart in place)");
                code = run(args);
            }
            if (code == CLOSED) code = 0;
        } catch (Throwable failure) { failure.printStackTrace(System.err); code = 5; }
        System.err.flush();
        System.exit(code);
    }

    private static int usage() {
        log("usage: oneios-display (--session DIR | --socket PATH) [--takeover] [--wait SECONDS] [--logical WxH]"
            + " [--hz N] [--format bgra|rgbx] [--dataspace auto|unknown|srgb|p3|scrgb|scrgb-linear] [--no-projection] [--no-direct]");
        return 2;
    }

    /** The value of a --dataspace name; -2 for a name that is not one. */
    static int dataspace(String name) {
        for (int i = 0; i < DATASPACE_NAMES.length; i++) if (DATASPACE_NAMES[i].equals(name)) return DATASPACES[i];
        return -2;
    }

    /**
     * The layer's buffer format for a frame format: the frame's own layout (B,G,R,A for 8-bit frames, or R,G,B,X when
     * --format rgbx asks; RGBA_FP16 for half floats, which no option narrows: the copy does that only when the phone
     * gives no such buffer). 0 for a frame format this helper does not know.
     */
    static int bufferFormat(int frameFormat, int asked) {
        if (frameFormat == FRAME_RGBA16F) return RGBA_FP16;
        if (frameFormat == FRAME_BGRX) return asked == RGBX_8888 ? RGBX_8888 : BGRA_8888;
        return 0;
    }

    /**
     * Default 8-bit layer format when --format is omitted: RGBX_8888 on SM8475/taro or explicit Skia GL
     * RenderEngine (which aborts on BGRA_8888 external textures); BGRA_8888 otherwise (preserving S24 Ultra / Vulkan
     * defaults).
     */
    static int defaultFormat(String socModel, String boardPlatform, String renderEngineBackend) {
        if (renderEngineBackend != null && renderEngineBackend.toLowerCase(java.util.Locale.ROOT).startsWith("skiagl")) {
            return RGBX_8888;
        }
        if ("SM8475".equalsIgnoreCase(socModel) || "taro".equalsIgnoreCase(boardPlatform)) {
            return RGBX_8888;
        }
        return BGRA_8888;
    }

    private static String sysprop(String key) {
        try {
            return (String) Class.forName("android.os.SystemProperties")
                .getMethod("get", String.class, String.class)
                .invoke(null, key, "");
        } catch (Throwable ignored) {
            return "";
        }
    }

    private static int run(String[] args) throws Exception {
        String socket = null, lib = null, ready = null;
        int wait = 30, hz = 0, format = BGRA_8888, dataspace = -1;
        boolean takeover = false, projection = true, direct = true, formatExplicit = false;
        int[] logical = null;
        for (int i = 0; i < args.length; i++) {
            String a = args[i];
            if (a.equals("--takeover")) { takeover = true; continue; }
            if (a.equals("--no-projection")) { projection = false; continue; }
            if (a.equals("--no-direct")) { direct = false; continue; }   // xnuhost copies every frame into the memfd, as before
            if (i + 1 >= args.length) return usage();
            String v = args[++i];
            if (a.equals("--session")) { socket = v + "/display.sock"; ready = v + "/ready"; }
            else if (a.equals("--socket")) { socket = v; ready = null; }
            else if (a.equals("--lib")) lib = v;
            else if (a.equals("--wait")) wait = Integer.parseInt(v);
            else if (a.equals("--hz")) hz = Integer.parseInt(v);
            else if (a.equals("--logical")) { String[] p = v.split("x"); logical = new int[]{Integer.parseInt(p[0]), Integer.parseInt(p[1])}; }
            else if (a.equals("--format")) { format = v.equals("rgbx") ? RGBX_8888 : BGRA_8888; formatExplicit = true; }
            else if (a.equals("--dataspace")) { dataspace = dataspace(v); if (dataspace == -2) return usage(); }
            else return usage();
        }
        if (socket == null || lib == null) return usage();
        if (!formatExplicit) {
            format = defaultFormat(sysprop("ro.soc.model"), sysprop("ro.board.platform"), sysprop("debug.renderengine.backend"));
            if (format == RGBX_8888) {
                log("defaulting to RGBX_8888 (Skia GL RenderEngine aborts on BGRA_8888 external textures)");
            }
        }
        System.load(lib);
        if (takeover) nTakeoverServices();
        SC = Class.forName("android.view.SurfaceControl");
        TX = Class.forName("android.view.SurfaceControl$Transaction");

        // The socket first: without xnuhost there is nothing to show and no layer is made.
        long handle = nOpen(socket, wait * 1000);
        if (handle == 0) return 3;

        // Then the hinge, the panel and the frame: in a session xnuhost sizes the guest's frame from this report.
        Object transaction = TX.getConstructor().newInstance();
        boolean folded = nHinge(handle) > 0;
        Panel panel = panel(transaction, takeover && projection, takeover, logical, folded);
        Panel innerPanel = panel(transaction, false, false, logical, false);
        Panel coverPanel = panel(transaction, false, false, logical, true);
        Panel inactivePanel = folded ? innerPanel : coverPanel;
        if (inactivePanel.token != null && shouldPowerOffOther(panel.id, inactivePanel.id, takeover)) {
            powerOff(inactivePanel.token, inactivePanel.id);
        }
        log("reporting the panel to xnuhost: " + panel.width + "x" + panel.height + " at " + panel.hz + " Hz"
            + " (physical display " + panel.id + ", layer stack " + panel.stack + ", "
            + (folded ? "folded" : "unfolded") + ")");
        if (!nHello(handle, panel.width, panel.height, panel.hz, direct)) { nClose(handle); return 3; }
        int[] guest = nInfo(handle);
        int[] own = nBuffer(guest[3]);
        format = bufferFormat(guest[3], format);
        if (dataspace == -1) dataspace = own[1];
        log("guest frame " + guest[0] + "x" + guest[1] + ", stride " + guest[2] + ", format " + guest[3]
            + (guest[3] == FRAME_RGBA16F ? " (R,G,B,A half float, linear extended sRGB)" : " (B,G,R,X 8-bit sRGB)")
            + "; layer buffers in format " + format + ", dataspace " + Integer.toHexString(dataspace));
        if (hz <= 0) hz = panel.hz;

        Object layer = null, queue = null, surface = null;
        List<Background> backgrounds = new ArrayList<>();
        backgroundFor(backgrounds, panel, guest[0], guest[1]);
        backgroundFor(backgrounds, innerPanel, guest[0], guest[1]);
        backgroundFor(backgrounds, coverPanel, guest[0], guest[1]);
        Background shownBackground = null;
        long switchStartedNs = 0;
        int result;
        try {
            // The frame's layer: buffers of the guest's size. The guest renders the panel's native mode,
            // so in a session the layer covers the panel pixel for pixel, with no matrix and no bars;
            // a frame of another size (a mismatch) is scaled to the fit by the compositor (one sampling
            // on the GPU or in an overlay; this process only copies rows).
            layer = layer("OneiOS display");
            queue = queue("OneiOS display", layer, guest[0], guest[1], format);
            surface = queue.getClass().getMethod("createSurface").invoke(queue);
            while (true) {
                int[] fit = nFit(guest[0], guest[1], panel.width, panel.height);
                log("panel " + panel.width + "x" + panel.height + " at " + hz + " Hz; the frame at "
                    + fit[0] + "," + fit[1] + " " + fit[2] + "x" + fit[3]);
                Background activeBackground = backgroundFor(backgrounds, panel, guest[0], guest[1]);
                if (activeBackground != shownBackground) {
                    if (shownBackground != null) {
                        tx(transaction, "setVisibility", new Class<?>[]{SC, boolean.class}, shownBackground.layer, false);
                    }
                    if (activeBackground != null) {
                        place(transaction, activeBackground.layer, TOP - 1, activeBackground.panel.stack);
                    }
                    shownBackground = activeBackground;
                }
                boolean exact = fit[2] == guest[0] && fit[3] == guest[1];
                float sx = fit[2] / (float) guest[0], sy = fit[3] / (float) guest[1];
                Class<?>[] f4 = {SC, float.class, float.class, float.class, float.class};
                if (exact) log("the frame is the panel's size: shown 1:1, not scaled");
                else log("the frame is scaled to the panel");
                if (!tx(transaction, "setMatrix", f4, layer, sx, 0f, 0f, sy)
                    && !tx(transaction, "setScale", new Class<?>[]{SC, float.class, float.class}, layer, sx, sy))
                    log("the layer could not be scaled: the frame shows at its own size");
                if (!tx(transaction, "setPosition", new Class<?>[]{SC, float.class, float.class}, layer, (float) fit[0], (float) fit[1]))
                    log("the layer could not be placed");
                tx(transaction, "setOpaque", new Class<?>[]{SC, boolean.class}, layer, true);   // the guest's X byte is not alpha
                if (!tx(transaction, "setFrameRate", new Class<?>[]{SC, float.class, int.class}, layer, (float) hz, 0))
                    log("no frame rate vote: surfaceflinger keeps its own refresh rate");
                place(transaction, layer, TOP, panel.stack);
                tx(transaction, "apply", new Class<?>[]{});
                log("layer up on physical display " + panel.id + ", layer stack " + panel.stack);
                if (switchStartedNs != 0) {
                    long elapsedMs = (System.nanoTime() - switchStartedNs) / 1_000_000L;
                    log("hinge transition: switched to physical display " + panel.id + " in " + elapsedMs
                        + " ms; 0 display buffers allocated; background and frame layers changed together");
                    switchStartedNs = 0;
                }
                if (takeover) nTakeoverServices();
                result = nRun(handle, surface, layer, format, dataspace, ready);
                if (result == RESIZE) {
                    guest = nInfo(handle);
                    quiet(surface, "release");
                    quiet(queue, "destroy");
                    queue = queue("OneiOS display", layer, guest[0], guest[1], format);
                    surface = queue.getClass().getMethod("createSurface").invoke(queue);
                    continue;
                }
                if (result != HINGE) break;
                switchStartedNs = System.nanoTime();
                int next = nHinge(handle);
                if (next < 0) break;
                folded = next > 0;
                Panel previousPanel = panel;
                panel = folded ? coverPanel : innerPanel;
                powerOn(panel.token);
                if (previousPanel.token != null && shouldPowerOffOther(panel.id, previousPanel.id, takeover)) {
                    powerOff(previousPanel.token, previousPanel.id);
                }
                log("hinge: " + (folded ? "folded" : "unfolded") + "; switching to physical display "
                    + panel.id + ", layer stack " + panel.stack);
            }
        } finally {
            for (Object gone : new Object[]{layer}) {
                if (gone == null) continue;
                if (!tx(transaction, "remove", new Class<?>[]{SC}, gone)) tx(transaction, "hide", new Class<?>[]{SC}, gone);
            }
            tx(transaction, "apply", new Class<?>[]{});
            for (Background background : backgrounds) {
                if (!tx(transaction, "remove", new Class<?>[]{SC}, background.layer)) {
                    tx(transaction, "hide", new Class<?>[]{SC}, background.layer);
                }
                quiet(background.surface, "release");
                quiet(background.queue, "destroy");
            }
            quiet(surface, "release");
            quiet(queue, "destroy");
            nClose(handle);
        }
        log("layer removed");
        // nRun: 0 xnuhost closed the socket (End::Closed), 1 asked to stop (End::Stopped), 2 the hinge moved, < 0 a failure.
        return result < 0 ? 4 : result == 0 ? CLOSED : 0;
    }

    // ---- layers -------------------------------------------------------------------------------

    private static Object layer(String name) throws Exception {
        Object builder = Class.forName("android.view.SurfaceControl$Builder").getConstructor().newInstance();
        builder.getClass().getMethod("setName", String.class).invoke(builder, name);
        builder.getClass().getMethod("setBLASTLayer").invoke(builder);
        return builder.getClass().getMethod("build").invoke(builder);
    }

    private static Object queue(String name, Object layer, int width, int height, int format) throws Exception {
        Class<?> blast = Class.forName("android.graphics.BLASTBufferQueue");
        try {
            return blast.getConstructor(String.class, SC, int.class, int.class, int.class).newInstance(name, layer, width, height, format);
        } catch (NoSuchMethodException changed) {
            Object queue = blast.getConstructor(String.class, boolean.class).newInstance(name, false);
            blast.getMethod("update", SC, int.class, int.class, int.class).invoke(queue, layer, width, height, format);
            return queue;
        }
    }

    /** Top of a physical display's layer stack, and visible. */
    private static void place(Object transaction, Object layer, int z, int stack) throws Exception {
        if (!tx(transaction, "setLayer", new Class<?>[]{SC, int.class}, layer, z)) throw new IllegalStateException("setLayer is gone");
        if (!tx(transaction, "setLayerStack", new Class<?>[]{SC, int.class}, layer, stack)) log("no setLayerStack: the layer stays on the default stack");
        if (!tx(transaction, "show", new Class<?>[]{SC}, layer)
            && !tx(transaction, "setVisibility", new Class<?>[]{SC, boolean.class}, layer, true))
            throw new IllegalStateException("the layer cannot be shown");
    }

    private static boolean tx(Object transaction, String name, Class<?>[] types, Object... args) {
        try { TX.getMethod(name, types).invoke(transaction, args); return true; }
        catch (Throwable missing) { return false; }
    }

    private static void quiet(Object target, String method) {
        try { target.getClass().getMethod(method).invoke(target); } catch (Throwable ignored) { }
    }

    /** The cached background for a panel, or null when the guest frame already fits it exactly. */
    private static Background backgroundFor(List<Background> backgrounds, Panel panel, int guestWidth, int guestHeight)
            throws Exception {
        for (Background background : backgrounds) {
            if (background.panel.width == panel.width && background.panel.height == panel.height
                    && background.panel.stack == panel.stack) {
                return background;
            }
        }
        int[] fit = nFit(guestWidth, guestHeight, panel.width, panel.height);
        if (fit[2] == panel.width && fit[3] == panel.height) {
            return null;
        }
        Object back = layer("OneiOS display background");
        Object backQueue = queue("OneiOS display background", back, panel.width, panel.height, RGBX_8888);
        Object backSurface = backQueue.getClass().getMethod("createSurface").invoke(backQueue);
        Class<?> rect = Class.forName("android.graphics.Rect");
        Object canvas = backSurface.getClass().getMethod("lockCanvas", rect).invoke(backSurface, (Object) null);
        canvas.getClass().getMethod("drawColor", int.class).invoke(canvas, 0xff000000);
        backSurface.getClass().getMethod("unlockCanvasAndPost", Class.forName("android.graphics.Canvas")).invoke(backSurface, canvas);
        Background background = new Background(panel, back, backQueue, backSurface);
        backgrounds.add(background);
        log("preallocated the " + panel.width + "x" + panel.height + " background for display stack " + panel.stack);
        return background;
    }

    // ---- the panel ----------------------------------------------------------------------------

    /**
     * Width and height of the space layers are placed in, and the refresh rate to ask for.
     * In a takeover session (system_server gone, surfaceflinger restarted at the return) the panel is put in
     * its native mode, the largest it has, at that mode's highest refresh rate (One UI's resolution setting may
     * have left it at 1080x2340), and the display's projection is set to the mode, unrotated: the layer space
     * is then the panel's own pixels. Otherwise nothing of the display is changed: the logical size comes
     * from the display manager (One UI running), --logical, or the active mode.
     */
    private static Panel panel(Object transaction, boolean project, boolean takeover, int[] logical, boolean folded) {
        Object token = null;
        int[] mode = null;                 // pick(): active width, height, hz; native width, height, hz, id; active id
        long id = 0;
        int stack = 0;
        try {
            Object[] displays = displays();
            long[] ids = (long[]) displays[0];
            Object[] tokens = (Object[]) displays[1];
            int[] widths = new int[ids.length], heights = new int[ids.length];
            int[][] modes = new int[ids.length][];
            for (int i = 0; i < ids.length; i++) {
                modes[i] = mode(ids[i], tokens[i]);
                widths[i] = modes[i][0];
                heights[i] = modes[i][1];
            }
            int selected = pickDisplay(widths, heights, folded);
            id = ids[selected];
            token = tokens[selected];
            stack = selected;
            mode = modes[selected];
            log("panel modes: active " + mode[0] + "x" + mode[1] + " (mode id " + mode[7] + ", up to " + mode[2] + " Hz), native "
                + mode[3] + "x" + mode[4] + " at " + mode[5] + " Hz (mode id " + mode[6] + ")");
            if (takeover) {
                powerOn(token);
                // Asked in every takeover, not only when the size differs: One UI can leave the panel at its native
                // resolution with the refresh ranges capped at 60 Hz (Motion smoothness: Standard), which neither the
                // size nor the mode id shows (the port of orumanayurpanjayat-ux/OneiOS 84cb2ef).
                boolean was = isNative(mode);
                boolean asked = nativeMode(token, mode[6], mode[5]);
                if (asked && !was) {
                    // the switch happens at a vsync of surfaceflinger's: wait for it to be the active mode
                    for (int tries = 0; tries < 20 && !isNative(mode); tries++) {
                        Thread.sleep(50);
                        mode = mode(id, token);
                    }
                }
                log(takeoverLine(mode, asked, was));
            }
        } catch (Throwable unavailable) {
            log("the display's modes are not readable (" + unavailable + ")");
        }
        int hz = mode != null && mode[2] > 0 ? mode[2] : 120;
        if (project && token != null && mode != null) {
            try {
                Class<?> rect = Class.forName("android.graphics.Rect");
                Object full = rect.getConstructor(int.class, int.class, int.class, int.class).newInstance(0, 0, mode[0], mode[1]);
                TX.getMethod("setDisplayProjection", Class.forName("android.os.IBinder"), int.class, rect, rect)
                    .invoke(transaction, token, 0, full, full);
                TX.getMethod("apply").invoke(transaction);
                log("display projection set to the active mode " + mode[0] + "x" + mode[1]);
                Panel result = new Panel();
                result.width = mode[0]; result.height = mode[1]; result.hz = hz; result.id = id; result.token = token; result.stack = stack;
                return result;
            } catch (Throwable refused) {
                log("the display projection could not be set (" + refused + ")");
            }
        }
        if (!takeover && stack == 0) {
            try {
                Class<?> dm = Class.forName("android.hardware.display.DisplayManagerGlobal");
                Object instance = dm.getMethod("getInstance").invoke(null);
                Object info = dm.getMethod("getDisplayInfo", int.class).invoke(instance, 0);
                Panel result = new Panel();
                result.width = info.getClass().getField("logicalWidth").getInt(info);
                result.height = info.getClass().getField("logicalHeight").getInt(info);
                result.hz = hz; result.id = id; result.token = token; result.stack = stack;
                return result;
            } catch (Throwable noFramework) { /* system_server is not there: the next source */ }
        }
        Panel result = new Panel();
        if (logical != null && stack == 0) { result.width = logical[0]; result.height = logical[1]; }
        else if (mode != null) { result.width = mode[0]; result.height = mode[1]; }
        else { result.width = 1440; result.height = 3120; log("panel size unknown: assuming 1440x3120"); }
        result.hz = hz; result.id = id; result.token = token; result.stack = stack;
        return result;
    }

    /**
     * Asks surfaceflinger for the panel's native mode: the display's desired mode specs as they are, with the
     * default mode replaced and the refresh ranges opened up to that mode's rate (the object's shape changed
     * between Android releases, so it is read and written back rather than built). system_server, which
     * otherwise owns these specs, is gone in a session; the return restarts surfaceflinger, which starts from
     * its own boot mode again and gets One UI's specs when the framework is back.
     */
    private static boolean nativeMode(Object token, int id, int hz) {
        try {
            Class<?> binder = Class.forName("android.os.IBinder");
            Object specs = SC.getMethod("getDesiredDisplayModeSpecs", binder).invoke(null, token);
            if (specs == null) throw new IllegalStateException("no desired mode specs");
            specs.getClass().getField("defaultMode").setInt(specs, id);
            try { specs.getClass().getField("allowGroupSwitching").setBoolean(specs, true); } catch (NoSuchFieldException older) { /* Android 11 */ }
            for (String name : new String[]{"primaryRanges", "appRequestRanges"}) {
                try {
                    Object ranges = specs.getClass().getField(name).get(specs);
                    for (String part : new String[]{"physical", "render"}) {
                        Object range = ranges.getClass().getField(part).get(ranges);
                        range.getClass().getField("min").setFloat(range, 0f);
                        range.getClass().getField("max").setFloat(range, (float) hz);
                    }
                } catch (NoSuchFieldException older) {
                    // Android 13 and earlier: four floats on the specs themselves
                    String prefix = name.equals("primaryRanges") ? "primaryRefreshRate" : "appRequestRefreshRate";
                    specs.getClass().getField(prefix + "Min").setFloat(specs, 0f);
                    specs.getClass().getField(prefix + "Max").setFloat(specs, (float) hz);
                }
            }
            Object set = SC.getMethod("setDesiredDisplayModeSpecs", binder, specs.getClass()).invoke(null, token, specs);
            if (set instanceof Boolean && !((Boolean) set)) throw new IllegalStateException("surfaceflinger refused the mode specs");
            log("asked surfaceflinger for the native mode (id " + id + ", up to " + hz + " Hz)");
            return true;
        } catch (Throwable refused) {
            log("the native mode could not be asked for (" + refused + ")");
            return false;
        }
    }

    /**
     * Ensures the built-in display is in POWER_MODE_NORMAL in a takeover session: if One UI's screen slept during
     * switch preflight, system_server is gone and surfaceflinger stays in POWER_MODE_OFF (stalling both
     * ASurfaceTransaction direct-ahb and ANativeWindow posts). No-op when already on; the return restarts
     * surfaceflinger.
     */
    private static boolean powerOn(Object token) {
        try {
            Class<?> binder = Class.forName("android.os.IBinder");
            SC.getMethod("setDisplayPowerMode", binder, int.class).invoke(null, token, POWER_MODE_NORMAL);
            log("asked surfaceflinger for display power mode NORMAL");
            return true;
        } catch (Throwable refused) {
            log("the display power mode could not be set (" + refused + ")");
            return false;
        }
    }

    /** Only powers off a distinct secondary panel in takeover mode (single-panel devices keep activeId == otherId). */
    static boolean shouldPowerOffOther(long activeId, long otherId, boolean takeover) {
        return takeover && activeId != 0 && otherId != 0 && activeId != otherId;
    }

    private static boolean powerOff(Object token, long id) {
        try {
            Class<?> binder = Class.forName("android.os.IBinder");
            SC.getMethod("setDisplayPowerMode", binder, int.class).invoke(null, token, POWER_MODE_OFF);
            log("asked surfaceflinger for display power mode OFF on inactive physical display " + id);
            return true;
        } catch (Throwable refused) {
            log("the inactive display power mode could not be set (" + refused + ")");
            return false;
        }
    }

    /** Every physical display: {long[] ids, Object[] tokens}. */
    private static Object[] displays() throws Exception {
        try {
            // Android 14 and later: the calls moved to DisplayControl in services.jar (scrcpy's way in).
            String jars = System.getenv("SYSTEMSERVERCLASSPATH");
            if (jars == null || jars.isEmpty()) jars = "/system/framework/services.jar";
            ClassLoader loader = (ClassLoader) Class.forName("dalvik.system.PathClassLoader")
                .getConstructor(String.class, ClassLoader.class).newInstance(jars, ClassLoader.getSystemClassLoader());
            Class<?> control = loader.loadClass("com.android.server.display.DisplayControl");
            Method load = Runtime.class.getDeclaredMethod("loadLibrary0", Class.class, String.class);
            load.setAccessible(true);
            load.invoke(Runtime.getRuntime(), control, "android_servers");
            long[] ids = (long[]) control.getMethod("getPhysicalDisplayIds").invoke(null);
            Object[] tokens = new Object[ids.length];
            for (int i = 0; i < ids.length; i++) tokens[i] = control.getMethod("getPhysicalDisplayToken", long.class).invoke(null, ids[i]);
            return new Object[]{ids, tokens};
        } catch (Throwable older) {
            long[] ids = (long[]) SC.getMethod("getPhysicalDisplayIds").invoke(null);
            Object[] tokens = new Object[ids.length];
            for (int i = 0; i < ids.length; i++) tokens[i] = SC.getMethod("getPhysicalDisplayToken", long.class).invoke(null, ids[i]);
            return new Object[]{ids, tokens};
        }
    }

    /** The physical display for the hinge state: the smaller cover panel when folded, the larger inner panel otherwise. */
    static int pickDisplay(int[] widths, int[] heights, boolean folded) {
        if (widths.length == 0) return 0;
        int best = 0;
        long bestArea = (long) widths[0] * heights[0];
        for (int i = 1; i < widths.length; i++) {
            long area = (long) widths[i] * heights[i];
            if ((folded && area < bestArea) || (!folded && area > bestArea)) {
                best = i;
                bestArea = area;
            }
        }
        return best;
    }

    /**
     * {active width, height, the highest refresh rate among the modes of that size;
     *  native width, height, its highest refresh rate, the id of the native mode at that rate; the active mode's id}.
     * The native mode is the largest the panel has, not the one it is in.
     */
    private static int[] mode(long id, Object token) throws Exception {
        Object info;
        try { info = SC.getMethod("getDynamicDisplayInfo", long.class).invoke(null, id); }
        catch (NoSuchMethodException older) { info = SC.getMethod("getDynamicDisplayInfo", Class.forName("android.os.IBinder")).invoke(null, token); }
        if (colourLogged.add(id)) colour(info);
        int active = info.getClass().getField("activeDisplayModeId").getInt(info);
        Object[] modes = (Object[]) info.getClass().getField("supportedDisplayModes").get(info);
        int count = modes.length;
        int[] ids = new int[count], widths = new int[count], heights = new int[count], rates = new int[count];
        for (int i = 0; i < count; i++) {
            Object m = modes[i];
            ids[i] = m.getClass().getField("id").getInt(m);
            widths[i] = m.getClass().getField("width").getInt(m);
            heights[i] = m.getClass().getField("height").getInt(m);
            float rate;
            try { rate = m.getClass().getField("peakRefreshRate").getFloat(m); }
            catch (NoSuchFieldException older) { rate = m.getClass().getField("refreshRate").getFloat(m); }
            rates[i] = Math.round(rate);
        }
        int[] picked = pick(ids, widths, heights, rates, active);
        if (picked == null) throw new IllegalStateException("no active mode");
        return picked;
    }

    private static final java.util.Set<Long> colourLogged = new java.util.HashSet<Long>();

    /**
     * What the panel says of its colours, read only (nothing is set): the colour mode One UI left it in, the modes
     * it has, and its HDR capabilities (the luminance surfaceflinger plans with). A layer of a wide dataspace may
     * make surfaceflinger pick another colour mode while the layer is shown; it goes back to its own choice when
     * the layer is gone, and the return restarts surfaceflinger.
     */
    private static void colour(Object info) {
        try {
            int active = info.getClass().getField("activeColorMode").getInt(info);
            int[] modes = (int[]) info.getClass().getField("supportedColorModes").get(info);
            StringBuilder list = new StringBuilder();
            for (int m : modes) list.append(list.length() > 0 ? "," : "").append(colourModeName(m));
            String line = "panel colour mode " + colourModeName(active) + " (of " + list + ")";
            try {
                Object hdr = info.getClass().getField("hdrCapabilities").get(info);
                if (hdr != null) {
                    int[] types = (int[]) hdr.getClass().getMethod("getSupportedHdrTypes").invoke(hdr);
                    float max = (Float) hdr.getClass().getMethod("getDesiredMaxLuminance").invoke(hdr);
                    float average = (Float) hdr.getClass().getMethod("getDesiredMaxAverageLuminance").invoke(hdr);
                    float min = (Float) hdr.getClass().getMethod("getDesiredMinLuminance").invoke(hdr);
                    line += "; HDR types " + java.util.Arrays.toString(types) + ", luminance max " + max + " nits, max average "
                        + average + ", min " + min;
                }
            } catch (Throwable noHdr) { line += "; HDR capabilities not readable (" + noHdr + ")"; }
            log(line);
        } catch (Throwable unavailable) {
            log("the panel's colour modes are not readable (" + unavailable + ")");
        }
    }

    /** Android's ColorMode values (graphics.common), by name where this helper knows them. */
    static String colourModeName(int mode) {
        switch (mode) {
            case 0: return "NATIVE";
            case 7: return "SRGB";
            case 8: return "ADOBE_RGB";
            case 9: return "DISPLAY_P3";
            case 10: return "BT2020";
            case 11: return "BT2100_PQ";
            case 12: return "BT2100_HLG";
            case 13: return "DISPLAY_BT2020";
            default: return Integer.toString(mode);
        }
    }

    /** The choice among the modes, apart from the framework (see mode()); null without the active mode. */
    static int[] pick(int[] ids, int[] widths, int[] heights, int[] rates, int active) {
        int width = 0, height = 0;
        for (int i = 0; i < ids.length; i++) if (ids[i] == active) { width = widths[i]; height = heights[i]; }
        if (width <= 0 || height <= 0) return null;
        int best = 0, nativeAt = -1;
        for (int i = 0; i < ids.length; i++) {
            if (widths[i] == width && heights[i] == height && rates[i] > best) best = rates[i];
            if (widths[i] <= 0 || heights[i] <= 0) continue;
            long area = (long) widths[i] * heights[i], most = nativeAt < 0 ? 0 : (long) widths[nativeAt] * heights[nativeAt];
            if (nativeAt < 0 || area > most || (area == most && widths[i] == widths[nativeAt] && rates[i] > rates[nativeAt])) nativeAt = i;
        }
        return new int[]{width, height, best, widths[nativeAt], heights[nativeAt], rates[nativeAt], ids[nativeAt], active};
    }

    /** pick()'s answer: the active mode is the native one, by id (the same size at a lower rate is another mode). */
    static boolean isNative(int[] mode) {
        return mode[0] == mode[3] && mode[1] == mode[4] && mode[7] == mode[6];
    }

    /** The takeover's line after the request: pick()'s answer, whether surfaceflinger took the specs, was it native before. */
    static String takeoverLine(int[] mode, boolean asked, boolean was) {
        String active = mode[0] + "x" + mode[1] + " (mode id " + mode[7] + ")";
        boolean sameSize = mode[0] == mode[3] && mode[1] == mode[4];
        String frame = sameSize ? "the frame is shown 1:1" : "the guest's frame is scaled to it";
        if (!asked) return "the native mode was not asked for: the panel stays at " + active + "; " + frame;
        if (isNative(mode)) return "the panel is in its native mode " + active + ", refresh ranges open to " + mode[5] + " Hz"
            + (was ? " (it was already in that mode: only the ranges were asked for)" : "");
        return "the native mode (id " + mode[6] + ") is not active after 1 s: the panel stays at " + active + "; " + frame;
    }
}
