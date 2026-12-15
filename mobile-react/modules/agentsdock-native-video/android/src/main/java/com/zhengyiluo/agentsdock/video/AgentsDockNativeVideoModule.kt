package com.zhengyiluo.agentsdock.video

import android.graphics.Bitmap
import android.media.MediaDataSource
import android.media.MediaMetadataRetriever
import android.net.Uri
import android.util.Base64
import androidx.media3.common.util.UnstableApi
import androidx.media3.datasource.DataSource
import androidx.media3.datasource.DataSpec
import expo.modules.kotlin.exception.Exceptions
import expo.modules.kotlin.functions.Coroutine
import expo.modules.kotlin.modules.Module
import expo.modules.kotlin.modules.ModuleDefinition
import expo.modules.video.buildCacheDataSourceFactory
import expo.modules.video.generateThumbnailAtTime
import expo.modules.video.records.VideoSource
import expo.modules.video.records.VideoThumbnailOptions
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import java.io.ByteArrayOutputStream
import java.io.File
import java.util.concurrent.ConcurrentHashMap
import kotlin.time.Duration.Companion.milliseconds

@androidx.annotation.OptIn(UnstableApi::class)
class AgentsDockNativeVideoModule : Module() {
  private val cancelled = ConcurrentHashMap.newKeySet<String>()

  override fun definition() = ModuleDefinition {
    Name("AgentsDockNativeVideo")

    // JS can dismiss a tile before its async work starts.
    Function("cancelThumbnail") { id: String -> cancelled.add(id) }

    AsyncFunction("generateThumbnailAsync") Coroutine { id: String, url: String, headers: Map<String, String>, size: Long ->
      val context = appContext.reactContext ?: throw Exceptions.ReactContextLost()
      val uri = Uri.parse(url)
      try {
        withContext(Dispatchers.IO) {
          check(id !in cancelled)
          val retriever = MediaMetadataRetriever()
          try {
            if (uri.scheme == "file") {
              val clip = File(requireNotNull(uri.path)).canonicalFile
              require(clip.parentFile == File(context.cacheDir, "agentsdock-video-previews").canonicalFile)
              retriever.setDataSource(clip.path)
            } else {
              require(uri.scheme == "https" || uri.scheme == "http")
              val video = VideoSource(uri = uri, headers = headers, useCaching = true)
              val source = buildCacheDataSourceFactory(context, video).createDataSource()
              retriever.setDataSource(CachedFrames(uri, source, size) { id in cancelled })
            }
            check(id !in cancelled)
            val duration = retriever.extractMetadata(MediaMetadataRetriever.METADATA_KEY_DURATION)?.toLongOrNull() ?: 0L
            val time = (duration / 20).coerceIn(0L, 500L).milliseconds
            val frame = retriever.generateThumbnailAtTime(time, VideoThumbnailOptions(320, 180))
            val jpeg = ByteArrayOutputStream()
            check(frame.ref.compress(Bitmap.CompressFormat.JPEG, 90, jpeg))
            "data:image/jpeg;base64," + Base64.encodeToString(jpeg.toByteArray(), Base64.NO_WRAP)
          } finally {
            retriever.release()
          }
        }
      } finally {
        cancelled.remove(id)
      }
    }
  }
}

// setDataSource(url, headers) would let Android's frame retriever open a
// separate HTTP connection, even when the entire movie is in Media3.
@androidx.annotation.OptIn(UnstableApi::class)
private class CachedFrames(
  private val uri: Uri,
  private val source: DataSource,
  private val length: Long,
  private val cancelled: () -> Boolean,
) : MediaDataSource() {
  // Stagefright seeks back and forth by tens of bytes while parsing MP4.
  // Give it one aligned window, so each miss fills a bounded Media3 range.
  private val window = ByteArray(512 * 1024)
  private var start = -1L
  private var count = 0

  override fun getSize() = length

  @Synchronized
  override fun readAt(position: Long, buffer: ByteArray, offset: Int, size: Int): Int {
    if (size == 0) return 0
    if (cancelled() || (length >= 0 && position >= length)) return -1
    if (position < start || position >= start + count) {
      start = position - position % window.size
      count = 0
      val limit = if (length < 0) window.size else minOf(length - start, window.size.toLong()).toInt()
      try {
        source.open(DataSpec.Builder().setUri(uri).setPosition(start).setLength(limit.toLong()).build())
        while (count < limit && !cancelled()) {
          val read = source.read(window, count, limit - count)
          if (read < 0) break
          count += read
        }
      } finally {
        source.close()
      }
    }
    val index = (position - start).toInt()
    if (index >= count || cancelled()) return -1
    val copied = minOf(size, count - index)
    window.copyInto(buffer, offset, index, index + copied)
    return copied
  }

  override fun close() = Unit
}
