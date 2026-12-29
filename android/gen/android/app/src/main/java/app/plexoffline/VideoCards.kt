package app.plexoffline

import android.content.Context
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.graphics.Color
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.text.TextUtils
import android.text.format.DateUtils
import android.util.LruCache
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.widget.FrameLayout
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.ProgressBar
import android.widget.TextView
import androidx.core.view.isVisible
import androidx.recyclerview.widget.DiffUtil
import androidx.recyclerview.widget.ListAdapter
import androidx.recyclerview.widget.RecyclerView
import org.json.JSONObject
import java.util.concurrent.Executors

internal fun Context.videoDp(n: Int) = (n * resources.displayMetrics.density + 0.5f).toInt()
internal val videoAmber = Color.rgb(255, 179, 54)
internal val videoMuted = Color.rgb(175, 190, 210)
internal val videoPanel = Color.rgb(30, 39, 52)

internal fun Context.videoShape(fill: Int, radius: Int, border: Int? = null) = GradientDrawable().apply {
    setColor(fill)
    cornerRadius = videoDp(radius).toFloat()
    if (border != null) setStroke(videoDp(2), border)
}

internal data class HubVideo(
    val id: String, val title: String, val channel: String, val author: String, val published: Long,
    val public: Boolean, val position: Long, val duration: Long, val watched: Boolean,
    val reason: String, val saved: Boolean, val seen: Long = 0L, val reader: Boolean = false
) {
    val time get() = DateUtils.formatElapsedTime(position / 1000)
    val label get() = listOfNotNull(
        if (saved) "Saved" else null,
        when {
            watched -> "Watched"
            position > 0 -> "Resume $time"
            seen > 0 || reason == "YouTube history" -> "Viewed on YouTube"
            duration > 0 -> DateUtils.formatElapsedTime(duration / 1000)
            else -> null
        },
        author.takeIf { it.isNotBlank() },
        if (published > 0) DateUtils.getRelativeTimeSpanString(
            published, System.currentTimeMillis(), DateUtils.MINUTE_IN_MILLIS, DateUtils.FORMAT_ABBREV_RELATIVE
        ).toString() else null
    ).joinToString("  ·  ")

    companion object {
        fun parse(o: JSONObject, saved: Boolean, reader: Boolean = false): HubVideo {
            val id = o.getString("id")
            require(VideoLink.validId(id))
            return HubVideo(id, o.optString("title", id), o.optString("channel"), o.optString("author"),
                o.optLong("published"), o.optBoolean("public"), o.optLong("position"), o.optLong("duration"),
                o.optBoolean("watched"), o.optString("reason"), saved, o.optLong("seen"), reader)
        }
    }
}

internal object VideoThumbnails {
    private val pool = Executors.newFixedThreadPool(2)
    private val cache = object : LruCache<String, Bitmap>(6 * 1024 * 1024) {
        override fun sizeOf(key: String, value: Bitmap) = value.byteCount
    }

    @Volatile private var generation = 0

    fun clear() {
        generation++
        cache.evictAll()
    }

    fun bind(view: ImageView, id: String, persist: Boolean) {
        val ticket = generation
        view.tag = id
        val cached = cache[id]
        view.setImageBitmap(cached)
        if (cached != null || !VideoLink.validId(id)) return
        val ref = java.lang.ref.WeakReference(view)
        pool.execute {
            val target = ref.get() ?: return@execute
            if (target.tag != id || ticket != generation) return@execute
            val bitmap = cache[id] ?: runCatching {
                val bytes = checkNotNull(NativeBridge.nativeVideoThumbnail(id, persist))
                val opts = BitmapFactory.Options().apply { inJustDecodeBounds = true }
                BitmapFactory.decodeByteArray(bytes, 0, bytes.size, opts)
                check(opts.outWidth in 1..640 && opts.outHeight in 1..480)
                checkNotNull(BitmapFactory.decodeByteArray(bytes, 0, bytes.size))
            }.getOrNull() ?: return@execute
            target.post {
                if (ticket == generation && target.tag == id) {
                    cache.put(id, bitmap)
                    target.setImageBitmap(bitmap)
                }
            }
        }
    }
}

internal class VideoCards(
    private val play: (HubVideo) -> Unit,
    private val details: (HubVideo) -> Unit
) : ListAdapter<HubVideo, VideoCards.Holder>(object : DiffUtil.ItemCallback<HubVideo>() {
    override fun areItemsTheSame(old: HubVideo, new: HubVideo) = old.id == new.id
    override fun areContentsTheSame(old: HubVideo, new: HubVideo) = old == new
}) {
    class Holder(val card: LinearLayout) : RecyclerView.ViewHolder(card) {
        private val ctx = card.context
        private fun dp(n: Int) = ctx.videoDp(n)
        val thumbnail = ImageView(ctx).apply {
            scaleType = ImageView.ScaleType.CENTER_CROP
            setBackgroundColor(Color.rgb(39, 51, 67))
        }
        val title = TextView(ctx).apply {
            setTextColor(Color.WHITE)
            textSize = 17f
            typeface = Typeface.DEFAULT_BOLD
            maxLines = 2
            ellipsize = TextUtils.TruncateAt.END
        }
        val meta = TextView(ctx).apply {
            setTextColor(videoMuted)
            textSize = 13f
            maxLines = 2
            ellipsize = TextUtils.TruncateAt.END
        }
        val more = TextView(ctx).apply {
            text = "⋮"
            gravity = Gravity.CENTER
            textSize = 28f
            setTextColor(Color.WHITE)
            isFocusable = true
            background = ctx.videoShape(Color.TRANSPARENT, 12)
            setOnFocusChangeListener { _, focused ->
                background = ctx.videoShape(if (focused) videoAmber else Color.TRANSPARENT, 12)
                setTextColor(if (focused) Color.BLACK else Color.WHITE)
            }
        }
        val progress = ProgressBar(ctx, null, android.R.attr.progressBarStyleHorizontal).apply {
            max = 1000
            progressTintList = android.content.res.ColorStateList.valueOf(videoAmber)
        }

        init {
            card.orientation = LinearLayout.VERTICAL
            card.background = ctx.videoShape(videoPanel, 16)
            card.clipToOutline = true
            card.isFocusable = true
            card.setOnFocusChangeListener { _, focused ->
                card.foreground = if (focused) ctx.videoShape(Color.TRANSPARENT, 16, videoAmber) else null
            }
            card.layoutParams = RecyclerView.LayoutParams(-1, -2).apply {
                setMargins(dp(6), dp(5), dp(6), dp(11))
            }
            val image = object : FrameLayout(ctx) {
                override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
                    val w = MeasureSpec.getSize(widthMeasureSpec)
                    super.onMeasure(widthMeasureSpec, MeasureSpec.makeMeasureSpec(w * 9 / 16, MeasureSpec.EXACTLY))
                }
            }.apply {
                addView(thumbnail, FrameLayout.LayoutParams(-1, -1))
                addView(progress, FrameLayout.LayoutParams(-1, dp(6), Gravity.BOTTOM))
            }
            card.addView(image, -1, -2)
            val caption = LinearLayout(ctx).apply {
                orientation = LinearLayout.VERTICAL
                setPadding(dp(14), dp(11), 0, dp(14))
                addView(title, -1, -2)
                addView(meta, LinearLayout.LayoutParams(-1, -2).apply { topMargin = dp(6) })
            }
            card.addView(LinearLayout(ctx).apply {
                orientation = LinearLayout.HORIZONTAL
                addView(caption, LinearLayout.LayoutParams(0, -2, 1f))
                addView(more, LinearLayout.LayoutParams(dp(49), dp(54)))
            }, -1, -2)
        }
    }

    override fun onCreateViewHolder(parent: ViewGroup, type: Int) = Holder(LinearLayout(parent.context))

    override fun onBindViewHolder(holder: Holder, index: Int) {
        val item = getItem(index)
        holder.title.text = item.title
        holder.meta.text = item.label.ifBlank { item.reason }
        holder.meta.isVisible = holder.meta.text.isNotEmpty()
        holder.more.contentDescription = "Options for " + item.title
        holder.more.setOnClickListener { details(item) }
        holder.card.setOnClickListener { play(item) }
        holder.card.setOnLongClickListener { details(item); true }
        holder.progress.isVisible = item.position > 0 && item.duration > 0
        holder.progress.progress = (1000L * item.position / item.duration.coerceAtLeast(1L)).coerceIn(0, 1000).toInt()
        VideoThumbnails.bind(holder.thumbnail, item.id, persist = !item.reader)
    }

    override fun onViewRecycled(holder: Holder) {
        holder.thumbnail.tag = null
        holder.thumbnail.setImageDrawable(null)
    }
}
