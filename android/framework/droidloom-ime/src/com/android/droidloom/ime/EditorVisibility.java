package com.android.droidloom.ime;

/**
 * An editable InputConnection may remain alive while its keyboard is hidden,
 * and starting input on a focused editor does not open the keyboard until
 * Android requests it.
 *
 * The request may come before the editor is editable: Firefox asks while its
 * page field is being set up and restarts it as editable right after. Android
 * then takes the keyboard for shown and does not ask again, so the request is
 * kept until Android hides the keyboard, input finishes or the task changes.
 */
final class EditorVisibility {
    private boolean showRequested;
    private boolean editable;

    void start(boolean editable, boolean restarting, boolean taskChanged) {
        this.editable = editable;
        if (!restarting && taskChanged) showRequested = false;
    }

    void show(boolean editable) {
        this.editable = editable;
        showRequested = true;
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
