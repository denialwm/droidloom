package com.android.droidloom.ime;

/**
 * An editable InputConnection may remain alive while its keyboard is hidden,
 * and starting input on a focused editor does not open the keyboard until
 * Android requests it.
 */
final class EditorVisibility {
    private boolean showRequested;
    private boolean editable;

    void start(boolean editable, boolean restarting, boolean taskChanged) {
        this.editable = editable;
        if (!editable || (!restarting && taskChanged)) showRequested = false;
    }

    void show(boolean editable) {
        this.editable = editable;
        showRequested = editable;
    }

    void hide() {
        showRequested = false;
    }

    void finish() {
        editable = false;
        showRequested = false;
    }

    boolean dismissFromHost(long requestedShow, long currentShow) {
        if (!isVisible() || requestedShow != currentShow) return false;
        hide();
        return true;
    }

    boolean isVisible() { return showRequested && editable; }
}
