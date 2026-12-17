package sh.shifu.mobile

import android.app.NotificationChannel
import android.content.Context
import android.os.Build
import com.google.firebase.messaging.FirebaseMessagingService
import com.google.firebase.messaging.RemoteMessage

class PeakBotMessagingService : FirebaseMessagingService() {
  override fun onCreate() {
    super.onCreate()
    createPushChannel()
  }

  override fun onNewToken(token: String) {
    getSharedPreferences("peakbot_push", Context.MODE_PRIVATE)
      .edit()
      .putString("fcm_token", token)
      .commit()
  }

  override fun onMessageReceived(message: RemoteMessage) {
    // Foreground suppression: no tray entry is posted from this service.
  }

  private fun createPushChannel() {
    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
      val channel = NotificationChannel(
        "peakbot_push",
        "PeakBot",
        PUSH_IMPORTANCE_DEFAULT
      )
      channel.setSound(null, null)
      channel.enableVibration(false)
      pushChannelManager(this).createNotificationChannel(channel)
    }
  }
}
