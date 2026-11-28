               and throws CancellationException when the job is cancelled while the block runs,
               so anything constructed inside it can become unreachable without ever being
               handed back. A dropped dto is ordinary garbage; a dropped OwnedSkiaImage strands
               a full-size native Skia buffer that only a later GC + Cleaner can free, which is
               how zooming an SVG used to accumulate gigabytes of native memory. */
            val dto = if (isSvg && svgDocumentHandle >= 0L) {
                withContext(Dispatchers.IO) {
                    val renderW = viewportWidth.coerceAtLeast(1)
                    val renderH = viewportHeight.coerceAtLeast(1)
                    val bytes = NativeSvgPipeline.render(
                        svgDocumentHandle, renderW, renderH
                    ) ?: return@withContext null
                    NativeImagePipeline.parseResult(
                        requestId,
                        "${path}_svg_v${svgEditVersion}",
                        ImagePipelineRole.SVG_VIEWER,
                        bytes
                    )
                }