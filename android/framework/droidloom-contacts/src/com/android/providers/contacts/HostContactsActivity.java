/* Copyright 2026 Droidloom. SPDX-License-Identifier: GPL-3.0-or-later */
package com.android.providers.contacts;

import android.app.Activity;
import android.content.ContentResolver;
import android.content.ContentValues;
import android.content.Intent;
import android.database.Cursor;
import android.database.DatabaseUtils;
import android.net.Uri;
import android.os.Bundle;
import android.os.Parcelable;
import android.provider.ContactsContract;
import android.provider.ContactsContract.CommonDataKinds.Email;
import android.provider.ContactsContract.CommonDataKinds.Event;
import android.provider.ContactsContract.CommonDataKinds.Nickname;
import android.provider.ContactsContract.CommonDataKinds.Note;
import android.provider.ContactsContract.CommonDataKinds.Organization;
import android.provider.ContactsContract.CommonDataKinds.Phone;
import android.provider.ContactsContract.CommonDataKinds.StructuredName;
import android.provider.ContactsContract.CommonDataKinds.StructuredPostal;
import android.provider.ContactsContract.CommonDataKinds.Website;
import android.provider.ContactsContract.Contacts;
import android.provider.ContactsContract.Data;
import android.provider.ContactsContract.Intents.Insert;
import android.provider.ContactsContract.PhoneLookup;
import android.provider.ContactsContract.RawContacts;
import android.text.TextUtils;
import android.util.ArrayMap;
import android.util.Log;
import com.android.droidloom.runtime.HostChannel;
import com.android.vcard.VCardComposer;
import com.android.vcard.VCardConfig;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;
import java.util.Map;

/**
 * A contacts app without a window: the host's shows, edits and adds contacts.
 *
 * <p>A contact of the host goes by its identifier. Any other, new or an app's
 * own, goes as a vCard: the user looks at it and saves it on the host, or not.
 * The asking app hears nothing back.
 */
public final class HostContactsActivity extends Activity {
    private static final String TAG = "DroidloomContacts";
    private static final List<String> SHARED = Arrays.asList(StructuredName.CONTENT_ITEM_TYPE,
            Nickname.CONTENT_ITEM_TYPE, Phone.CONTENT_ITEM_TYPE, Email.CONTENT_ITEM_TYPE,
            StructuredPostal.CONTENT_ITEM_TYPE, Organization.CONTENT_ITEM_TYPE,
            Website.CONTENT_ITEM_TYPE, Event.CONTENT_ITEM_TYPE, Note.CONTENT_ITEM_TYPE);
    private static final String[][] PHONES = {{Insert.PHONE, Insert.PHONE_TYPE},
            {Insert.SECONDARY_PHONE, Insert.SECONDARY_PHONE_TYPE},
            {Insert.TERTIARY_PHONE, Insert.TERTIARY_PHONE_TYPE}};
    private static final String[][] EMAILS = {{Insert.EMAIL, Insert.EMAIL_TYPE},
            {Insert.SECONDARY_EMAIL, Insert.SECONDARY_EMAIL_TYPE},
            {Insert.TERTIARY_EMAIL, Insert.TERTIARY_EMAIL_TYPE}};
    private static final int LONGEST_TEXT = 2000;
    /** What the host reads of one request. */
    private static final int LONGEST_MESSAGE = 16384;

    @Override public void onCreate(Bundle state) {
        super.onCreate(state);
        Intent asked = getIntent();
        Thread worker = new Thread(() -> send(asked), "droidloom-contact");
        worker.setDaemon(true);
        worker.start();
        finish();
    }

    private void send(Intent asked) {
        try (HostChannel host = HostChannel.open(HostChannel.LINKS)) {
            String message = message(asked);
            if (message != null)
                host.getOutputStream().write(message.getBytes(StandardCharsets.UTF_8));
        } catch (Exception error) {
            Log.w(TAG, "The host took no contact: " + error.getClass().getSimpleName());
        }
    }

    /** What the host is asked to open: a contact's identifier or a vCard. */
    private String message(Intent asked) {
        Uri uri = asked.getData();
        Map<String, List<ContentValues>> rows = new ArrayMap<>();
        if (uri != null && !Intent.ACTION_INSERT.equals(asked.getAction())) {
            long contact = contact(uri, rows);
            if (contact >= 0) {
                String uid = text(RawContacts.CONTENT_URI, RawContacts.SOURCE_ID,
                        RawContacts.CONTACT_ID + "=" + contact + " AND " + HostContacts.LOCAL_HOSTS);
                if (uid != null) return "contact:" + uid;
                read(contact, rows);
            }
        }
        read(asked.getExtras(), rows);
        if (rows.isEmpty() && !Intent.ACTION_INSERT.equals(asked.getAction())) return null;
        String card = card(rows);
        // Only a note is that long.
        if (card.getBytes(StandardCharsets.UTF_8).length > LONGEST_MESSAGE
                && rows.remove(Note.CONTENT_ITEM_TYPE) != null) card = card(rows);
        return card;
    }

    private String card(Map<String, List<ContentValues>> rows) {
        return new VCardComposer(this, VCardConfig.VCARD_TYPE_V30_GENERIC
                | VCardConfig.FLAG_REFRAIN_PHONE_NUMBER_FORMATTING, "UTF-8").buildVCard(rows);
    }

    /** The contact {@code uri} is about, or -1 and what it says of a new one. */
    private long contact(Uri uri, Map<String, List<ContentValues>> rows) {
        String part = uri.getSchemeSpecificPart();
        if ("tel".equals(uri.getScheme())) {
            add(rows, Phone.CONTENT_ITEM_TYPE, Phone.NUMBER, part, Phone.TYPE, Phone.TYPE_MOBILE);
            return id(Uri.withAppendedPath(PhoneLookup.CONTENT_FILTER_URI, Uri.encode(part)),
                    PhoneLookup.CONTACT_ID);
        }
        if ("mailto".equals(uri.getScheme())) {
            part = part.split("\\?", 2)[0];
            add(rows, Email.CONTENT_ITEM_TYPE, Email.ADDRESS, part, Email.TYPE, Email.TYPE_HOME);
            return id(Uri.withAppendedPath(Email.CONTENT_LOOKUP_URI, Uri.encode(part)),
                    Email.CONTACT_ID);
        }
        // Any app can name any provider here; only this one is asked.
        if (!ContactsContract.AUTHORITY.equals(uri.getAuthority())) return -1;
        String type = getContentResolver().getType(uri);
        if (Contacts.CONTENT_ITEM_TYPE.equals(type)) return id(uri, Contacts._ID);
        if (RawContacts.CONTENT_ITEM_TYPE.equals(type)) return id(uri, RawContacts.CONTACT_ID);
        return -1;
    }

    private long id(Uri uri, String column) {
        String id = text(uri, column, null);
        return id == null ? -1 : Long.parseLong(id);
    }

    private String text(Uri uri, String column, String selection) {
        ContentResolver resolver = getContentResolver();
        try (Cursor cursor = resolver.query(uri, new String[] {column}, selection, null, null)) {
            return cursor != null && cursor.moveToFirst() ? cursor.getString(0) : null;
        }
    }

    /** A contact an app keeps in Android. */
    private void read(long contact, Map<String, List<ContentValues>> rows) {
        rows.clear();
        try (Cursor cursor = getContentResolver().query(Data.CONTENT_URI, null,
                Data.CONTACT_ID + "=" + contact, null, null)) {
            while (cursor != null && cursor.moveToNext()) {
                String type = cursor.getString(cursor.getColumnIndexOrThrow(Data.MIMETYPE));
                if (!SHARED.contains(type)) continue;
                ContentValues values = new ContentValues();
                DatabaseUtils.cursorRowToContentValues(cursor, values);
                rows.computeIfAbsent(type, key -> new ArrayList<>()).add(values);
            }
        }
    }

    /** What an app fills in for a new contact. */
    private static void read(Bundle extras, Map<String, List<ContentValues>> rows) {
        if (extras == null) return;
        String name = text(extras, Insert.NAME);
        if (name != null) {
            rows.remove(StructuredName.CONTENT_ITEM_TYPE);
            add(rows, StructuredName.CONTENT_ITEM_TYPE, StructuredName.DISPLAY_NAME, name, null, 0);
        }
        for (String[] phone : PHONES)
            add(rows, Phone.CONTENT_ITEM_TYPE, Phone.NUMBER, text(extras, phone[0]), Phone.TYPE,
                    type(extras, phone[1], Phone.TYPE_MOBILE));
        for (String[] email : EMAILS)
            add(rows, Email.CONTENT_ITEM_TYPE, Email.ADDRESS, text(extras, email[0]), Email.TYPE,
                    type(extras, email[1], Email.TYPE_HOME));
        add(rows, StructuredPostal.CONTENT_ITEM_TYPE, StructuredPostal.FORMATTED_ADDRESS,
                text(extras, Insert.POSTAL), StructuredPostal.TYPE,
                type(extras, Insert.POSTAL_TYPE, StructuredPostal.TYPE_HOME));
        add(rows, Note.CONTENT_ITEM_TYPE, Note.NOTE, text(extras, Insert.NOTES), null, 0);
        String company = text(extras, Insert.COMPANY), title = text(extras, Insert.JOB_TITLE);
        if (company != null || title != null) {
            ContentValues values = new ContentValues();
            values.put(Organization.COMPANY, company);
            values.put(Organization.TITLE, title);
            rows.computeIfAbsent(Organization.CONTENT_ITEM_TYPE, key -> new ArrayList<>()).add(values);
        }
        ArrayList<ContentValues> more = extras.getParcelableArrayList(Insert.DATA, ContentValues.class);
        if (more == null) return;
        for (Parcelable row : more) {
            ContentValues values = (ContentValues) row;
            String type = values == null ? null : values.getAsString(Data.MIMETYPE);
            if (SHARED.contains(type))
                rows.computeIfAbsent(type, key -> new ArrayList<>()).add(values);
        }
    }

    private static void add(Map<String, List<ContentValues>> rows, String kind, String column,
            String value, String typeColumn, int type) {
        if (value == null) return;
        ContentValues values = new ContentValues();
        values.put(column, value);
        if (typeColumn != null) values.put(typeColumn, type);
        rows.computeIfAbsent(kind, key -> new ArrayList<>()).add(values);
    }

    private static String text(Bundle extras, String key) {
        CharSequence text = extras.getCharSequence(key);
        if (TextUtils.isEmpty(text)) return null;
        return text.subSequence(0, Math.min(text.length(), LONGEST_TEXT)).toString();
    }

    /** An app gives a type's number, or a label of its own. */
    private static int type(Bundle extras, String key, int otherwise) {
        return extras.get(key) instanceof Integer type && type > 0 ? type : otherwise;
    }
}
