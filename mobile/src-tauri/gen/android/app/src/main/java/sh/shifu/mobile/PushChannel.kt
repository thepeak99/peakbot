package sh.shifu.mobile

import android.app.NotificationManager
import android.content.Context

internal val PUSH_IMPORTANCE_DEFAULT: Int = NotificationManager.IMPORTANCE_DEFAULT

internal fun pushChannelManager(context: Context): NotificationManager =
    context.getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
