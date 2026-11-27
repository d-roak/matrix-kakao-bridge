// Sends one message through KakaoTalk. Run as root with app_process:
//   CLASSPATH=helper.jar app_process / kmb.SendHelper /data/local/tmp/kmb-<hex>.json
// Java is needed because `am` cannot attach a RemoteInput result or a list of URIs to an intent.
// Prints exactly one line: KMB_OK, "KMB_REJECTED why" (not sent) or "KMB_UNKNOWN why".
package kmb;

import android.app.RemoteInput;
import android.content.ComponentName;
import android.content.Intent;
import android.net.Uri;
import android.os.Bundle;
import android.os.IBinder;
import java.io.File;
import java.lang.reflect.Method;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.util.ArrayList;
import org.json.JSONObject;

public final class SendHelper {
	private static final String PACKAGE = "com.kakao.talk";
	private static final String SERVICE = PACKAGE + ".notification.NotificationActionService";
	private static final String MEDIA_DIR = "file:///sdcard/Android/data/" + PACKAGE + "/files/";
	private static boolean dispatched = false;

	public static void main(String[] args) {
		String result;
		try {
			if (args.length != 1 || !args[0].matches("/data/local/tmp/kmb-[0-9a-f]+\\.json")) {
				throw new IllegalArgumentException("expected one payload path");
			}
			File file = new File(args[0]);
			String json = new String(Files.readAllBytes(file.toPath()), StandardCharsets.UTF_8);
			if (!file.delete()) {
				throw new IllegalStateException("cannot delete payload");
			}
			JSONObject payload = new JSONObject(json);
			String kind = payload.getString("kind");
			if (kind.equals("text")) {
				sendText(payload);
			} else if (kind.equals("image")) {
				sendImage(payload);
			} else {
				throw new IllegalArgumentException("kind must be text or image");
			}
			result = "KMB_OK";
		} catch (Throwable t) {
			Throwable cause = t.getCause() != null ? t.getCause() : t;
			// Only the class name: exception messages could echo message content.
			result = (dispatched ? "KMB_UNKNOWN " : "KMB_REJECTED ") + cause.getClass().getName();
			if (cause instanceof IllegalArgumentException || cause instanceof IllegalStateException) {
				result += ": " + cause.getMessage();
			}
		}
		System.out.println(result);
		System.out.flush();
		System.exit(0);
	}

	private static Object activityManager() throws Exception {
		IBinder binder = (IBinder) Class.forName("android.os.ServiceManager")
				.getMethod("getService", String.class)
				.invoke(null, "activity");
		return Class.forName("android.app.IActivityManager$Stub")
				.getMethod("asInterface", IBinder.class)
				.invoke(null, binder);
	}

	/** Hidden API signatures change between releases, so the argument count is checked. */
	private static Method method(Object target, String name, int parameters) {
		for (Method m : target.getClass().getMethods()) {
			if (m.getName().equals(name) && m.getParameterTypes().length == parameters) {
				return m;
			}
		}
		throw new IllegalStateException("this Android version has no " + name + " with " + parameters + " parameters");
	}

	private static void sendText(JSONObject payload) throws Exception {
		Intent intent = new Intent("com.kakao.talk.notification.REPLY_MESSAGE");
		intent.setComponent(new ComponentName(PACKAGE, SERVICE));
		intent.putExtra("noti_referer", payload.getString("referer"));
		intent.putExtra("chat_id", payload.getLong("chat_id"));
		intent.putExtra("is_chat_thread_notification", false);
		// Required from KakaoTalk 26.10, ignored before.
		intent.putExtra("recipient_id", payload.getLong("recipient_id"));
		Bundle results = new Bundle();
		results.putCharSequence("reply_message", payload.getString("text"));
		RemoteInput input = new RemoteInput.Builder("reply_message").build();
		RemoteInput.addResultsToIntent(new RemoteInput[] {input}, intent, results);

		Object am = activityManager();
		// Android 14: caller, service, resolvedType, requireForeground, callingPackage, featureId, userId
		Method start = method(am, "startService", 7);
		dispatched = true;
		ComponentName started = (ComponentName) start.invoke(am, null, intent, null, false, "com.android.shell", null, 0);
		if (started == null || !started.equals(intent.getComponent())) {
			dispatched = false;
			throw new IllegalStateException("KakaoTalk service did not start");
		}
	}

	private static void sendImage(JSONObject payload) throws Exception {
		String name = payload.getString("file");
		if (!name.matches("kmb-[0-9a-f]+\\.(jpg|png|gif|webp)")) {
			throw new IllegalArgumentException("unexpected file name");
		}
		ArrayList<Uri> uris = new ArrayList<>();
		uris.add(Uri.parse(MEDIA_DIR + name));
		Intent intent = new Intent(Intent.ACTION_SEND_MULTIPLE);
		intent.setPackage(PACKAGE);
		intent.setType("image/*");
		intent.putParcelableArrayListExtra(Intent.EXTRA_STREAM, uris);
		intent.putExtra("key_id", payload.getLong("chat_id"));
		intent.putExtra("key_type", 1);
		intent.putExtra("key_from_direct_share", true);
		intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK | Intent.FLAG_ACTIVITY_CLEAR_TOP);

		Object am = activityManager();
		// Android 14: caller, callingPackage, featureId, intent, resolvedType, resultTo, resultWho,
		// requestCode, flags, profilerInfo, options
		Method start = method(am, "startActivityWithFeature", 11);
		dispatched = true;
		int code = (Integer) start.invoke(
				am, null, "com.android.shell", null, intent, "image/*", null, null, 0, 0, null, null);
		// Negative start codes mean the activity was not started.
		if (code < 0) {
			dispatched = false;
			throw new IllegalStateException("share activity refused with code " + code);
		}
	}
}
