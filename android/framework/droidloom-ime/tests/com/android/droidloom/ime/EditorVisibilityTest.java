package com.android.droidloom.ime;

/** Host-JVM regression tests; no Android process or UI required. */
public final class EditorVisibilityTest {
    private static void check(boolean value) {
        if (!value) throw new AssertionError();
    }

    public static void main(String[] args) {
        EditorVisibility state = new EditorVisibility();
        // Starting input on a newly focused editor does not open the keyboard
        // without an explicit show request from Android.
        state.start(true, false, true);
        check(!state.isVisible());
        // Tapping the field requests the soft keyboard.
        state.show(true);
        check(state.isVisible());
        state.hide();
        check(!state.isVisible());
        // Phone hides its keyboard, then restarts a still-editable connection.
        state.start(true, true, false);
        check(!state.isVisible());
        state.start(true, true, false);
        check(!state.isVisible());
        // Explicitly refocusing/showing the same editor is allowed.
        state.show(true);
        check(state.isVisible());
        state.start(true, true, false);
        check(state.isVisible());
        // Moving focus to another editable field in the same task keeps an open
        // keyboard up (e.g. pressing Next on the OSK).
        state.start(true, false, false);
        check(state.isVisible());
        // Switching to a different task does not carry the previous task's
        // keyboard across without a show request for the new task.
        state.start(true, false, true);
        check(!state.isVisible());
        state.show(true);
        check(state.isVisible());
        state.hide();
        state.finish();
        check(!state.isVisible());
        // A genuinely new editor still waits for a show request.
        state.start(true, false, false);
        check(!state.isVisible());
        state.show(true);
        check(state.isVisible());
        // Passing through a page without a field closes the keyboard; Android
        // still takes it for shown, so the next field opens it.
        state.start(false, true, false);
        check(!state.isVisible());
        state.start(true, true, false);
        check(state.isVisible());
        state.finish();
        check(!state.isVisible());
        // Firefox asks before its field is editable, then restarts it.
        state.start(false, false, false);
        state.show(false);
        check(!state.isVisible());
        state.start(true, true, false);
        check(state.isVisible());
        state.finish();
        // Such a request ends when Android hides the keyboard,
        state.start(false, false, false);
        state.show(false);
        state.hide();
        state.start(true, true, false);
        check(!state.isVisible());
        // when input finishes,
        state.start(false, false, false);
        state.show(false);
        state.finish();
        state.start(true, false, false);
        check(!state.isVisible());
        // and when another task's editor starts.
        state.start(false, false, false);
        state.show(false);
        state.start(true, false, true);
        check(!state.isVisible());
        state.show(true);
        check(!state.dismissFromHost(4, 5));
        check(state.isVisible());
        check(state.dismissFromHost(5, 5));
        check(!state.isVisible());
        check(!state.dismissFromHost(5, 5));
        state.start(true, true, false);
        check(!state.isVisible());
        // A second tap on the same focused editor asks to show again.
        state.show(true);
        check(state.isVisible());
        check(!state.dismissFromHost(5, 6));
        check(state.isVisible());
        System.out.println("EditorVisibility: 30 lifecycle assertions passed");
    }
}
