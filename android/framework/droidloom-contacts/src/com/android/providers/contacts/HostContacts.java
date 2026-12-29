/* Copyright 2026 Droidloom. SPDX-License-Identifier: GPL-3.0-or-later */
package com.android.providers.contacts;

import android.accounts.Account;
import android.content.ContentProviderOperation;
import android.content.ContentProviderResult;
import android.content.ContentResolver;
import android.content.ContentUris;
import android.content.ContentValues;
import android.content.Context;
import android.database.Cursor;
import android.database.DatabaseUtils;
import android.database.sqlite.SQLiteDatabase;
import android.net.Uri;
import android.os.Process;
import android.provider.ContactsContract;
import android.provider.ContactsContract.Contacts;
import android.provider.ContactsContract.Data;
import android.provider.ContactsContract.RawContacts;
import android.text.TextUtils;
import android.util.ArrayMap;
import android.util.Log;
import com.android.droidloom.runtime.HostChannel;
import com.android.vcard.VCardConfig;
import com.android.vcard.VCardEntry;
import com.android.vcard.VCardEntryConstructor;
import com.android.vcard.VCardEntryHandler;
import com.android.vcard.VCardParser;
import com.android.vcard.VCardParser_V21;
import com.android.vcard.VCardParser_V30;
import com.android.vcard.VCardParser_V40;
import java.io.ByteArrayInputStream;
import java.io.ByteArrayOutputStream;
import java.io.EOFException;
import java.io.File;
import java.io.IOException;
import java.io.InputStream;
import java.nio.ByteBuffer;
import java.nio.ByteOrder;
import java.nio.charset.StandardCharsets;
import java.security.MessageDigest;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;
import java.util.Map;

/**
 * The host's contacts are Android's contacts.
 *
 * <p>The host sends the vCards Android may see when this provider starts and
 * after each change. They are the raw contacts of the local account with a
 * source id, the card's identifier; {@link RawContacts#SYNC1} keeps the hash of
 * the card they were made from, so only cards that changed are written. No app
 * can change or remove them, nor make a row that looks like one. What Android
 * itself keeps about a contact, such as a star or a ringtone, stays its own.
 *
 * <p>An app keeps contacts of its own in its own account, or in the local one
 * without a source id. They stay in Android: nothing is ever sent to the host.
 * A Google account gets none, and the local account is the default one.
 *
 * <p>All of it is in a database and a photo folder apart from the ones of
 * Android's own provider, which come back as they were when it does.
 */
final class HostContacts {
    static final String BUILD_ABI = "DROIDLOOM_HOST_CONTACTS_ABI=1;";
    /** The host owns the contacts for as long as this provider is the one installed. */
    static final boolean OWNED = true;
    static final String DATABASE_NAME = "host_contacts.db";

    private static final String TAG = "DroidloomContacts";
    private static final String GOOGLE = "com.google";
    private static final byte[] MAGIC = "DLDEV001".getBytes(StandardCharsets.US_ASCII);
    private static final int MAX_RECORD = 8192;
    private static final int CARD = 112, TEXT = 113, END = 114;
    /** Changes when the rows made from a card do, to make them all again. */
    private static final String ROWS = "1";
    /** AbstractContactsProvider takes less than 500 between two yields. */
    private static final int MAX_ROWS = 400;
    private static final int MAX_BATCH_BYTES = 4 << 20;
    private static final long FIRST_WAIT = 1000, LONGEST_WAIT = 60 * 1000;

    /** Columns of a host contact that are Android's own to change. */
    private static final List<String> ANDROIDS = Arrays.asList(RawContacts.STARRED,
            RawContacts.PINNED, RawContacts.SEND_TO_VOICEMAIL, RawContacts.CUSTOM_RINGTONE,
            Contacts.RAW_TIMES_CONTACTED, Contacts.RAW_LAST_TIME_CONTACTED);
    private static final String HOSTS_ROW = ContactsDatabaseHelper.RawContactsColumns.ACCOUNT_ID
            + "=" + ContactsDatabaseHelper.Clauses.LOCAL_ACCOUNT_ID
            + " AND " + RawContacts.SOURCE_ID + " IS NOT NULL";

    /** Set on the thread that writes the host's contacts. */
    private static final ThreadLocal<Boolean> sRefilling = ThreadLocal.withInitial(() -> false);

    private final Context context;
    private final ContentResolver resolver;

    HostContacts(Context context) {
        this.context = context;
        resolver = context.getContentResolver();
    }

    // What the provider asks before it writes.

    static boolean refilling() {
        return sRefilling.get();
    }

    static File photos(Context context) {
        return new File(context.getFilesDir(), "host");
    }

    /** Whether this raw contact is the host's, and the caller is not. */
    static boolean keeps(SQLiteDatabase db, long rawContactId) {
        return !refilling() && isHosts(db, rawContactId);
    }

    private static boolean isHosts(SQLiteDatabase db, long rawContactId) {
        return DatabaseUtils.queryNumEntries(db, ContactsDatabaseHelper.Tables.RAW_CONTACTS,
                RawContacts._ID + "=? AND " + HOSTS_ROW,
                new String[] {Long.toString(rawContactId)}) > 0;
    }

    /**
     * The raw contacts an app may remove from a contact the host is in, or null
     * for a contact the host is not in.
     */
    static List<Long> others(SQLiteDatabase db, long contactId) {
        if (refilling()) return null;
        List<Long> others = new ArrayList<>();
        boolean hosts = false;
        try (Cursor rows = db.query(ContactsDatabaseHelper.Tables.RAW_CONTACTS,
                new String[] {RawContacts._ID}, RawContacts.CONTACT_ID + "=?",
                new String[] {Long.toString(contactId)}, null, null, null)) {
            while (rows.moveToNext()) {
                if (isHosts(db, rows.getLong(0))) hosts = true;
                else others.add(rows.getLong(0));
            }
        }
        return hosts ? others : null;
    }

    /** What an app may change in a raw contact. */
    static ContentValues update(SQLiteDatabase db, long rawContactId, ContentValues values) {
        if (refilling()) return values;
        boolean moves = values.containsKey(RawContacts.ACCOUNT_NAME)
                || values.containsKey(RawContacts.ACCOUNT_TYPE)
                || values.containsKey(RawContacts.DATA_SET);
        boolean hosts = isHosts(db, rawContactId);
        // A source id in the local account is the host's mark. The provider
        // checks a move itself, once it knows the account it goes to.
        boolean marks = !hosts && !moves && values.containsKey(RawContacts.SOURCE_ID)
                && DatabaseUtils.queryNumEntries(db, ContactsDatabaseHelper.Tables.RAW_CONTACTS,
                        RawContacts._ID + "=? AND "
                                + ContactsDatabaseHelper.RawContactsColumns.ACCOUNT_ID + "="
                                + ContactsDatabaseHelper.Clauses.LOCAL_ACCOUNT_ID,
                        new String[] {Long.toString(rawContactId)}) > 0;
        if (!hosts && !marks) return values;
        // The caller's values serve every raw contact of its update.
        ContentValues allowed = new ContentValues(values);
        if (marks) allowed.remove(RawContacts.SOURCE_ID);
        else for (String column : values.keySet()) if (!ANDROIDS.contains(column)) allowed.remove(column);
        return allowed;
    }

    /**
     * The account new rows go to. Google's contacts sync gets an error, as for
     * an account that is gone; a contact an app saves there stays in Android.
     */
    static AccountWithDataSet account(AccountWithDataSet account, boolean syncAdapter) {
        if (account == null) return AccountWithDataSet.LOCAL;
        if (!GOOGLE.equals(account.getAccountType())) return account;
        if (syncAdapter)
            throw new IllegalArgumentException("The host has the contacts, not a Google account");
        return AccountWithDataSet.LOCAL;
    }

    /** Google's contacts sync could only fail. */
    static void stopGoogleSync(Account[] accounts) {
        for (Account account : accounts) {
            if (!GOOGLE.equals(account.type)
                    || !ContentResolver.getSyncAutomatically(account, ContactsContract.AUTHORITY)) continue;
            ContentResolver.setSyncAutomatically(account, ContactsContract.AUTHORITY, false);
            Log.i(TAG, "Contacts sync turned off for a Google account");
        }
    }

    // The host's contacts, written as they come.

    /** Called while Android creates the provider, which the worker writes through. */
    void start() {
        Thread worker = new Thread(this::follow, "droidloom-contacts");
        worker.setDaemon(true);
        context.getMainExecutor().execute(worker::start);
    }

    private void follow() {
        Process.setThreadPriority(Process.THREAD_PRIORITY_BACKGROUND);
        Log.i(TAG, BUILD_ABI + " contacts come from the host");
        long wait = FIRST_WAIT;
        while (true) {
            try (HostChannel host = HostChannel.open(HostChannel.CONTACTS)) {
                Records records = new Records(host.getInputStream());
                while (true) {
                    records.next();
                    refill(records);
                    wait = FIRST_WAIT;
                }
            } catch (Exception error) {
                // Not the message: it may hold a contact.
                Log.w(TAG, "Host contacts: " + error.getClass().getSimpleName());
            }
            try { Thread.sleep(wait); } catch (InterruptedException ignored) { }
            wait = Math.min(wait * 2, LONGEST_WAIT);
        }
    }

    /** A raw contact made from a card. */
    private static final class Row {
        final long id;
        final String hash;
        Row(long id, String hash) { this.id = id; this.hash = hash; }
    }

    /** Reads every contact of the host, and makes the rows say the same. */
    private void refill(Records records) throws Exception {
        Map<String, Row> gone = rows();
        ArrayList<ContentProviderOperation> operations = new ArrayList<>();
        int bytes = 0, written = 0, failed = 0;
        while (records.kind != END) {
            if (records.kind != CARD) throw new IOException("Host contacts out of order");
            String uid = records.text();
            ByteArrayOutputStream text = new ByteArrayOutputStream();
            while (records.next() == TEXT) records.copy(text);
            byte[] card = text.toByteArray();
            String hash = hash(card);
            Row row = gone.remove(uid);
            if (row != null && hash.equals(row.hash)) continue;
            int before = operations.size();
            try {
                write(operations, uid, hash, card, row);
            } catch (Exception error) {
                // One card Android cannot read does not keep the others back.
                operations.subList(before, operations.size()).clear();
                if (row != null) gone.put(uid, row);
                failed++;
                continue;
            }
            written++;
            bytes += card.length;
            if (operations.size() >= MAX_ROWS || bytes >= MAX_BATCH_BYTES) {
                apply(operations);
                bytes = 0;
            }
        }
        for (Row row : gone.values()) {
            operations.add(ContentProviderOperation.newDelete(rawContact(row.id))
                    .withYieldAllowed(true).build());
        }
        apply(operations);
        if (written + failed + gone.size() > 0)
            Log.i(TAG, "Host contacts: " + written + " written, " + gone.size() + " removed, "
                    + failed + " not readable");
    }

    private Map<String, Row> rows() {
        Map<String, Row> rows = new ArrayMap<>();
        try (Cursor cursor = resolver.query(RawContacts.CONTENT_URI,
                new String[] {RawContacts._ID, RawContacts.SOURCE_ID, RawContacts.SYNC1}, LOCAL_HOSTS,
                null, null)) {
            if (cursor == null) throw new IllegalStateException("No contacts database");
            while (cursor.moveToNext())
                rows.put(cursor.getString(1), new Row(cursor.getLong(0), cursor.getString(2)));
        }
        return rows;
    }

    /** The same rows as {@link #HOSTS_ROW}, as an app can ask for them. */
    static final String LOCAL_HOSTS = RawContacts.ACCOUNT_NAME + " IS NULL AND "
            + RawContacts.ACCOUNT_TYPE + " IS NULL AND " + RawContacts.DATA_SET + " IS NULL AND "
            + RawContacts.SOURCE_ID + " IS NOT NULL";

    /** The rows of one card, in place of the ones it had. */
    private void write(ArrayList<ContentProviderOperation> operations, String uid, String hash,
            byte[] card, Row row) throws Exception {
        List<ContentValues> data = data(parse(card));
        int contact = operations.size();
        if (row == null) {
            operations.add(ContentProviderOperation.newInsert(asHost(RawContacts.CONTENT_URI))
                    .withValue(RawContacts.ACCOUNT_NAME, null)
                    .withValue(RawContacts.ACCOUNT_TYPE, null)
                    .withValue(RawContacts.SOURCE_ID, uid)
                    .withValue(RawContacts.SYNC1, hash)
                    .withValue(RawContacts.RAW_CONTACT_IS_READ_ONLY, 1)
                    .withYieldAllowed(true).build());
        } else {
            operations.add(ContentProviderOperation.newDelete(asHost(Data.CONTENT_URI))
                    .withSelection(Data.RAW_CONTACT_ID + "=?", new String[] {Long.toString(row.id)})
                    .withYieldAllowed(true).build());
            operations.add(ContentProviderOperation.newUpdate(rawContact(row.id))
                    .withValue(RawContacts.SYNC1, hash).build());
        }
        for (ContentValues values : data) {
            ContentProviderOperation.Builder insert =
                    ContentProviderOperation.newInsert(asHost(Data.CONTENT_URI)).withValues(values);
            if (row == null) insert.withValueBackReference(Data.RAW_CONTACT_ID, contact);
            else insert.withValue(Data.RAW_CONTACT_ID, row.id);
            operations.add(insert.build());
        }
    }

    /** Writes and empties {@code operations}. */
    private void apply(ArrayList<ContentProviderOperation> operations) throws Exception {
        if (operations.isEmpty()) return;
        sRefilling.set(true);
        try {
            resolver.applyBatch(ContactsContract.AUTHORITY, operations);
        } finally {
            sRefilling.set(false);
        }
        operations.clear();
    }

    private static VCardEntry parse(byte[] card) throws Exception {
        String version = version(new String(card, StandardCharsets.UTF_8));
        // The numbers stay as the host has them.
        int flags = VCardConfig.FLAG_REFRAIN_PHONE_NUMBER_FORMATTING;
        int type;
        VCardParser parser;
        if (version.startsWith("4")) {
            type = VCardConfig.VCARD_TYPE_V40_GENERIC | flags;
            parser = new VCardParser_V40(type);
        } else if (version.startsWith("2")) {
            type = VCardConfig.VCARD_TYPE_V21_GENERIC | flags;
            parser = new VCardParser_V21(type);
        } else {
            type = VCardConfig.VCARD_TYPE_V30_GENERIC | flags;
            parser = new VCardParser_V30(type);
        }
        VCardEntryConstructor constructor = new VCardEntryConstructor(type);
        VCardEntry[] parsed = new VCardEntry[1];
        constructor.addEntryHandler(new VCardEntryHandler() {
            @Override public void onStart() { }
            @Override public void onEntryCreated(VCardEntry entry) { parsed[0] = entry; }
            @Override public void onEnd() { }
        });
        parser.addInterpreter(constructor);
        parser.parse(new ByteArrayInputStream(card));
        if (parsed[0] == null) throw new IOException("No vCard");
        return parsed[0];
    }

    private static String version(String card) {
        for (String line : card.split("\r?\n"))
            if (line.regionMatches(true, 0, "VERSION:", 0, 8)) return line.substring(8).trim();
        return "3.0";
    }

    /** The data rows of a card, without the raw contact they belong to. */
    private List<ContentValues> data(VCardEntry entry) {
        List<ContentValues> rows = new ArrayList<>();
        ContentProviderResult[] none = {new ContentProviderResult(rawContact(0))};
        for (ContentProviderOperation operation
                : entry.constructInsertOperations(resolver, new ArrayList<>())) {
            if (!Data.CONTENT_URI.equals(operation.getUri()) || rows.size() == MAX_ROWS) continue;
            ContentValues values = operation.resolveValueBackReferences(none, 1);
            if (values == null || TextUtils.isEmpty(values.getAsString(Data.MIMETYPE))) continue;
            values.remove(Data.RAW_CONTACT_ID);
            values.put(Data.IS_READ_ONLY, 1);
            rows.add(values);
        }
        return rows;
    }

    private static Uri rawContact(long id) {
        return asHost(ContentUris.withAppendedId(RawContacts.CONTENT_URI, id));
    }

    /** Removes at once what it deletes, and asks no account to sync. */
    private static Uri asHost(Uri uri) {
        return uri.buildUpon()
                .appendQueryParameter(ContactsContract.CALLER_IS_SYNCADAPTER, "true").build();
    }

    private static String hash(byte[] card) throws Exception {
        MessageDigest digest = MessageDigest.getInstance("SHA-256");
        digest.update(ROWS.getBytes(StandardCharsets.UTF_8));
        StringBuilder hash = new StringBuilder();
        for (byte part : digest.digest(card)) hash.append(String.format("%02x", part));
        return hash.toString();
    }

    /** The host's contacts, one record in each packet. */
    private static final class Records {
        private final InputStream input;
        private final byte[] bytes = new byte[MAX_RECORD];
        private int length;
        int kind;

        Records(InputStream input) { this.input = input; }

        int next() throws IOException {
            length = input.read(bytes);
            if (length <= 0) throw new EOFException();
            if (length < 12 || !Arrays.equals(MAGIC, 0, 8, bytes, 0, 8))
                throw new IOException("Not a contacts record");
            kind = ByteBuffer.wrap(bytes, 8, 4).order(ByteOrder.LITTLE_ENDIAN).getInt();
            return kind;
        }
        String text() { return new String(bytes, 12, length - 12, StandardCharsets.UTF_8); }
        void copy(ByteArrayOutputStream text) { text.write(bytes, 12, length - 12); }
    }
}
