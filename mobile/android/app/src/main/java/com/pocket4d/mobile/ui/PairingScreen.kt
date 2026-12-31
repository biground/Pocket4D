package com.pocket4d.mobile.ui

import android.Manifest
import android.content.pm.PackageManager
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.camera.core.CameraSelector
import androidx.camera.core.ExperimentalGetImage
import androidx.camera.core.ImageAnalysis
import androidx.camera.core.Preview
import androidx.camera.lifecycle.ProcessCameraProvider
import androidx.camera.view.PreviewView
import androidx.compose.animation.core.FastOutSlowInEasing
import androidx.compose.animation.core.RepeatMode
import androidx.compose.animation.core.animateFloat
import androidx.compose.animation.core.infiniteRepeatable
import androidx.compose.animation.core.rememberInfiniteTransition
import androidx.compose.animation.core.tween
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Icon
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.Path
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.graphics.StrokeCap
import androidx.compose.ui.graphics.StrokeJoin
import androidx.compose.ui.graphics.drawscope.Stroke
import androidx.compose.ui.platform.LocalClipboardManager
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.core.content.ContextCompat
import androidx.lifecycle.compose.LocalLifecycleOwner
import com.google.mlkit.vision.barcode.BarcodeScannerOptions
import com.google.mlkit.vision.barcode.BarcodeScanning
import com.google.mlkit.vision.barcode.common.Barcode
import com.google.mlkit.vision.common.InputImage
import com.pocket4d.mobile.P4dViewModel
import com.pocket4d.mobile.data.InvitePreview
import com.pocket4d.mobile.ui.theme.P4dTypeScale
import com.pocket4d.mobile.ui.theme.p4dColors
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicBoolean

/**
 * 1:1 with `#pairingSheetBackdrop` in `wo188-mobile-redesign-opus.html`:
 * Clean iOS grouped pairing experience backed by real CameraX + ML Kit QR scanning and
 * `p4dpair2:` invite enrollment.
 */
@Composable
fun PairingScreen(viewModel: P4dViewModel) {
    val state by viewModel.pairingState.collectAsState()
    val hosts by viewModel.hosts.collectAsState()
    val clipboard = LocalClipboardManager.current
    val p4d = p4dColors()
    var pairTab by remember { mutableIntStateOf(0) } // 0 = 扫码, 1 = 配对码

    Column(
        modifier = Modifier
            .fillMaxSize()
            .background(p4d.bgGrouped)
            .statusBarsPadding(),
    ) {
        // Minimal top header (`52dp`)
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .height(52.dp)
                .padding(horizontal = 4.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            if (hosts.isNotEmpty()) {
                P4dIconButton(
                    icon = P4dIcons.ChevronLeft,
                    contentDescription = "返回",
                    iconSize = 24.dp,
                    onClick = { viewModel.navigateHome() },
                )
            } else {
                Spacer(Modifier.size(16.dp))
            }
            Text(
                text = "连接电脑",
                modifier = Modifier.weight(1f),
                fontSize = if (hosts.isEmpty()) P4dTypeScale.display else P4dTypeScale.nav,
                fontWeight = if (hosts.isEmpty()) FontWeight.Bold else FontWeight.SemiBold,
                color = p4d.t1,
            )
        }

        Column(
            modifier = Modifier
                .fillMaxSize()
                .verticalScroll(rememberScrollState())
                .navigationBarsPadding()
                .imePadding()
                .padding(horizontal = 16.dp, vertical = 8.dp),
            verticalArrangement = Arrangement.spacedBy(16.dp),
        ) {
            // Sliding segmented control (`扫码` | `配对码`)
            P4dSegmentedControl(
                count = 2,
                selectedIndex = pairTab,
                onSelect = { pairTab = it },
                modifier = Modifier.fillMaxWidth(),
                itemHeight = 34.dp,
            ) { idx, selected ->
                Text(
                    text = if (idx == 0) "扫码" else "配对码",
                    fontSize = P4dTypeScale.secondary,
                    fontWeight = if (selected) FontWeight.SemiBold else FontWeight.Medium,
                    color = if (selected) p4d.t1 else p4d.t2,
                )
            }

            if (pairTab == 0 && state.preview == null) {
                OpusQrScannerBox(
                    onCodeScanned = { code ->
                        pairTab = 1
                        viewModel.previewInvite(code)
                    },
                )
                Text(
                    text = "在电脑端打开 设置 › 手机配对",
                    modifier = Modifier.fillMaxWidth(),
                    textAlign = TextAlign.Center,
                    fontSize = P4dTypeScale.secondary,
                    color = p4d.t2,
                )
            } else {
                Text(
                    text = "粘贴电脑端生成的配对码（p4dpair2:）",
                    modifier = Modifier.fillMaxWidth(),
                    textAlign = TextAlign.Center,
                    fontSize = P4dTypeScale.secondary,
                    color = p4d.t2,
                )

                BasicTextField(
                    value = state.codeInput,
                    onValueChange = { viewModel.updatePairingCode(it) },
                    modifier = Modifier.fillMaxWidth(),
                    textStyle = TextStyle(
                        fontFamily = FontFamily.Monospace,
                        fontSize = 14.sp,
                        lineHeight = 20.sp,
                        color = p4d.t1,
                    ),
                    minLines = 3,
                    maxLines = 5,
                    cursorBrush = SolidColor(p4d.accent),
                    decorationBox = { inner ->
                        Box(
                            modifier = Modifier
                                .fillMaxWidth()
                                .heightIn(min = 96.dp)
                                .clip(RoundedCornerShape(14.dp))
                                .background(p4d.group)
                                .padding(horizontal = 16.dp, vertical = 14.dp),
                        ) {
                            if (state.codeInput.isEmpty()) {
                                Text(
                                    text = "在此粘贴配对码",
                                    fontSize = P4dTypeScale.primary,
                                    color = p4d.t3,
                                )
                            }
                            inner()
                        }
                    },
                )

                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.spacedBy(10.dp),
                ) {
                    Box(
                        modifier = Modifier
                            .weight(1f)
                            .height(50.dp)
                            .clip(RoundedCornerShape(14.dp))
                            .background(p4d.fill)
                            .clickable(role = Role.Button) {
                                val text = clipboard.getText()?.text.orEmpty().trim()
                                if (text.isNotEmpty()) {
                                    viewModel.previewInvite(text)
                                }
                            },
                        contentAlignment = Alignment.Center,
                    ) {
                        Text("粘贴剪贴板", fontSize = P4dTypeScale.primary, fontWeight = FontWeight.SemiBold, color = p4d.t1)
                    }

                    val canParse = state.codeInput.isNotBlank() && !state.isPreviewLoading && !state.isEnrolling
                    Box(
                        modifier = Modifier
                            .weight(1.3f)
                            .height(50.dp)
                            .clip(RoundedCornerShape(14.dp))
                            .background(if (canParse) p4d.accent else p4d.fill2)
                            .clickable(enabled = canParse, role = Role.Button) { viewModel.previewInvite() },
                        contentAlignment = Alignment.Center,
                    ) {
                        if (state.isPreviewLoading) {
                            DeliveryLoadingMark(18, p4d.onAccent)
                        } else {
                            Text(
                                text = "解析配对",
                                fontSize = P4dTypeScale.primary,
                                fontWeight = FontWeight.SemiBold,
                                color = if (canParse) p4d.onAccent else p4d.t3,
                            )
                        }
                    }
                }
            }

            state.errorMessage?.let { error ->
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .clip(RoundedCornerShape(14.dp))
                        .background(p4d.redTint)
                        .padding(14.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(10.dp),
                ) {
                    Icon(P4dIcons.Info, contentDescription = null, modifier = Modifier.size(18.dp), tint = p4d.red)
                    Text(text = error, fontSize = P4dTypeScale.secondary, color = p4d.red)
                }
            }

            state.preview?.let { preview ->
                val previewMatchesInput = state.previewedCode != null &&
                    state.previewedCode == state.codeInput.trim()
                OpusInvitePreviewGroup(
                    preview = preview,
                    isEnrolling = state.isEnrolling,
                    confirmEnabled = previewMatchesInput && !preview.expired && !state.isEnrolling,
                    onConfirm = { viewModel.confirmEnrollInvite() },
                    onRescan = {
                        viewModel.resetPairingForRescan()
                        pairTab = 0
                    },
                )
            }

            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(horizontal = 8.dp, vertical = 4.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(6.dp, Alignment.CenterHorizontally),
            ) {
                Icon(P4dIcons.Lock, contentDescription = null, modifier = Modifier.size(14.dp), tint = p4d.t3)
                Text(
                    text = "端到端 mTLS 双向证书加密连接",
                    fontSize = 13.sp,
                    color = p4d.t3,
                )
            }
        }
    }
}

@Composable
@androidx.annotation.OptIn(ExperimentalGetImage::class)
private fun OpusQrScannerBox(onCodeScanned: (String) -> Unit) {
    val p4d = p4dColors()
    val context = LocalContext.current
    val lifecycleOwner = LocalLifecycleOwner.current
    var hasCameraPermission by remember {
        mutableStateOf(
            ContextCompat.checkSelfPermission(context, Manifest.permission.CAMERA) ==
                PackageManager.PERMISSION_GRANTED
        )
    }
    var permissionDenied by remember { mutableStateOf(false) }

    val launcher = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) { granted ->
        hasCameraPermission = granted
        permissionDenied = !granted
    }
    LaunchedEffect(Unit) {
        if (!hasCameraPermission) launcher.launch(Manifest.permission.CAMERA)
    }

    val active = remember { AtomicBoolean(true) }
    val found = remember { AtomicBoolean(false) }
    val executor = remember { Executors.newSingleThreadExecutor() }
    val scanner = remember {
        BarcodeScanning.getClient(
            BarcodeScannerOptions.Builder()
                .setBarcodeFormats(Barcode.FORMAT_QR_CODE)
                .build()
        )
    }
    var cameraProvider by remember { mutableStateOf<ProcessCameraProvider?>(null) }

    DisposableEffect(Unit) {
        onDispose {
            active.set(false)
            cameraProvider?.unbindAll()
            scanner.close()
            executor.shutdown()
        }
    }

    val scanProgress by if (motionOn()) {
        rememberInfiniteTransition(label = "scan").animateFloat(
            initialValue = 0f,
            targetValue = 1f,
            animationSpec = infiniteRepeatable(tween(2400, easing = FastOutSlowInEasing), RepeatMode.Reverse),
            label = "scan-y",
        )
    } else {
        remember { mutableStateOf(0.5f) }
    }

    Box(
        modifier = Modifier
            .fillMaxWidth()
            .height(260.dp)
            .clip(RoundedCornerShape(16.dp))
            .background(
                Brush.radialGradient(
                    colors = listOf(Color(0xFF1D1F24), Color(0xFF0A0A0B)),
                )
            ),
        contentAlignment = Alignment.Center,
    ) {
        if (!hasCameraPermission) {
            Column(
                modifier = Modifier.padding(24.dp),
                horizontalAlignment = Alignment.CenterHorizontally,
                verticalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                Icon(P4dIcons.Scan, contentDescription = null, modifier = Modifier.size(36.dp), tint = Color(0xFFE3E5EA))
                Text(
                    text = if (permissionDenied) "未获得相机权限，可切换「配对码」粘贴连接" else "需要相机权限以扫描配对二维码",
                    fontSize = P4dTypeScale.secondary,
                    color = Color(0xFFA3A6AD),
                    textAlign = TextAlign.Center,
                )
                Box(
                    modifier = Modifier
                        .height(40.dp)
                        .clip(RoundedCornerShape(20.dp))
                        .background(p4d.accent)
                        .clickable(role = Role.Button) { launcher.launch(Manifest.permission.CAMERA) }
                        .padding(horizontal = 18.dp),
                    contentAlignment = Alignment.Center,
                ) {
                    Text("授予相机权限", fontSize = P4dTypeScale.secondary, fontWeight = FontWeight.SemiBold, color = p4d.onAccent)
                }
            }
        } else {
            AndroidView(
                modifier = Modifier.fillMaxSize(),
                factory = { ctx ->
                    PreviewView(ctx).apply {
                        val previewView = this
                        val future = ProcessCameraProvider.getInstance(ctx)
                        future.addListener({
                            if (!active.get()) return@addListener
                            runCatching {
                                val provider = future.get()
                                cameraProvider = provider
                                val preview = Preview.Builder().build().apply {
                                    surfaceProvider = previewView.surfaceProvider
                                }
                                val analysis = ImageAnalysis.Builder()
                                    .setBackpressureStrategy(ImageAnalysis.STRATEGY_KEEP_ONLY_LATEST)
                                    .build()
                                analysis.setAnalyzer(executor) { frame ->
                                    val mediaImage = frame.image
                                    if (!active.get() || found.get() || mediaImage == null) {
                                        frame.close()
                                    } else {
                                        val input = InputImage.fromMediaImage(mediaImage, frame.imageInfo.rotationDegrees)
                                        scanner.process(input)
                                            .addOnSuccessListener { barcodes ->
                                                val raw = barcodes
                                                    .mapNotNull { it.rawValue?.trim() }
                                                    .firstOrNull {
                                                        it.startsWith("p4dpair2:", ignoreCase = true) ||
                                                            it.startsWith("sbpair2:", ignoreCase = true) ||
                                                            it.startsWith("wbpair2:", ignoreCase = true)
                                                    }
                                                if (raw != null && active.get() && found.compareAndSet(false, true)) {
                                                    onCodeScanned(raw)
                                                }
                                            }
                                            .addOnCompleteListener { frame.close() }
                                    }
                                }
                                provider.unbindAll()
                                provider.bindToLifecycle(
                                    lifecycleOwner,
                                    CameraSelector.DEFAULT_BACK_CAMERA,
                                    preview,
                                    analysis,
                                )
                            }
                        }, ContextCompat.getMainExecutor(ctx))
                    }
                },
            )

            // 1:1 `.scan-frame` 4-corner white L-brackets + animated horizontal scan laser
            Canvas(modifier = Modifier.size(168.dp)) {
                val strokePx = 3.dp.toPx()
                val arm = 28.dp.toPx()
                val r = 14.dp.toPx()
                val w = size.width
                val h = size.height
                val stroke = Stroke(width = strokePx, cap = StrokeCap.Round, join = StrokeJoin.Round)
                val bracketColor = Color.White.copy(alpha = 0.92f)

                val corners = Path().apply {
                    // Top-left
                    moveTo(0f, arm); lineTo(0f, r); quadraticTo(0f, 0f, r, 0f); lineTo(arm, 0f)
                    // Top-right
                    moveTo(w - arm, 0f); lineTo(w - r, 0f); quadraticTo(w, 0f, w, r); lineTo(w, arm)
                    // Bottom-left
                    moveTo(0f, h - arm); lineTo(0f, h - r); quadraticTo(0f, h, r, h); lineTo(arm, h)
                    // Bottom-right
                    moveTo(w - arm, h); lineTo(w - r, h); quadraticTo(w, h, w, h - r); lineTo(w, h - arm)
                }
                drawPath(corners, bracketColor, style = stroke)

                val pad = 14.dp.toPx()
                val lineY = pad + (h - pad * 2f) * scanProgress
                drawLine(
                    brush = Brush.horizontalGradient(
                        colors = listOf(Color.Transparent, Color.White.copy(alpha = 0.72f), Color.Transparent),
                        startX = pad,
                        endX = w - pad,
                    ),
                    start = Offset(pad, lineY),
                    end = Offset(w - pad, lineY),
                    strokeWidth = 1.5.dp.toPx(),
                )
            }
        }
    }
}

@Composable
private fun OpusInvitePreviewGroup(
    preview: InvitePreview,
    isEnrolling: Boolean,
    confirmEnabled: Boolean,
    onConfirm: () -> Unit,
    onRescan: () -> Unit,
) {
    val p4d = p4dColors()
    val expiresLabel = remember(preview.expiresAtMs) {
        if (preview.expiresAtMs <= 0L) "有效"
        else SimpleDateFormat("MM-dd HH:mm", Locale.getDefault()).format(Date(preview.expiresAtMs))
    }
    val channelLabel = buildList {
        if (preview.hasDirectEndpoints) add("局域网")
        if (preview.hasRelay) add("加密中继")
    }.joinToString(" · ").ifBlank { "默认通道" }

    Column(verticalArrangement = Arrangement.spacedBy(12.dp)) {
        InsetCard {
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(horizontal = 16.dp, vertical = 14.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                Box(
                    modifier = Modifier
                        .size(40.dp)
                        .clip(RoundedCornerShape(10.dp))
                        .background(p4d.accentTint),
                    contentAlignment = Alignment.Center,
                ) {
                    Icon(P4dIcons.Monitor, contentDescription = null, modifier = Modifier.size(22.dp), tint = p4d.accent)
                }
                Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                    Text(
                        text = preview.issuerDisplayName,
                        fontSize = P4dTypeScale.primary,
                        fontWeight = FontWeight.SemiBold,
                        color = p4d.t1,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                    Text(
                        text = if (preview.expired) "邀请已过期" else "$channelLabel · 有效期至 $expiresLabel",
                        fontSize = P4dTypeScale.secondary,
                        color = if (preview.expired) p4d.red else p4d.t3,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                }
                if (!preview.expired) {
                    Icon(P4dIcons.CheckCircle, contentDescription = null, modifier = Modifier.size(20.dp), tint = p4d.green)
                }
            }
        }

        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.spacedBy(10.dp),
        ) {
            Box(
                modifier = Modifier
                    .weight(1f)
                    .height(50.dp)
                    .clip(RoundedCornerShape(14.dp))
                    .background(p4d.fill)
                    .clickable(enabled = !isEnrolling, role = Role.Button, onClick = onRescan),
                contentAlignment = Alignment.Center,
            ) {
                Text("重新扫码", fontSize = P4dTypeScale.primary, fontWeight = FontWeight.SemiBold, color = p4d.t1)
            }
            Box(
                modifier = Modifier
                    .weight(1.5f)
                    .height(50.dp)
                    .clip(RoundedCornerShape(14.dp))
                    .background(if (confirmEnabled) p4d.accent else p4d.fill2)
                    .clickable(enabled = confirmEnabled, role = Role.Button, onClick = onConfirm),
                contentAlignment = Alignment.Center,
            ) {
                if (isEnrolling) {
                    DeliveryLoadingMark(18, p4d.onAccent)
                } else {
                    Text(
                        text = "确认配对",
                        fontSize = P4dTypeScale.primary,
                        fontWeight = FontWeight.SemiBold,
                        color = if (confirmEnabled) p4d.onAccent else p4d.t3,
                    )
                }
            }
        }
    }
}
