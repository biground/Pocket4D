package com.pocket4d.mobile

import android.app.Application
import android.content.Context
import android.net.Uri
import android.os.Build
import androidx.lifecycle.AndroidViewModel
import androidx.lifecycle.viewModelScope
import com.pocket4d.mobile.data.AndroidReleaseInfo
import com.pocket4d.mobile.data.AppUpdater
import com.pocket4d.mobile.data.CachedRemoteFile
import com.pocket4d.mobile.data.ContextFactKind
import com.pocket4d.mobile.data.ContextFactScope
import com.pocket4d.mobile.data.HostConnectionStatus
import com.pocket4d.mobile.data.InvitePreview
import com.pocket4d.mobile.data.MobileBridgeEvent
import com.pocket4d.mobile.data.ModelParsers
import com.pocket4d.mobile.data.PairedHostRecord
import com.pocket4d.mobile.data.PeerBridgeException
import com.pocket4d.mobile.data.PeerClient
import com.pocket4d.mobile.data.PendingAttachmentUploadState
import com.pocket4d.mobile.data.PendingInteractionRef
import com.pocket4d.mobile.data.PendingLocalAttachment
import com.pocket4d.mobile.data.RemoteCapabilities
import com.pocket4d.mobile.data.RemoteChangeSummary
import com.pocket4d.mobile.data.RemoteContextProposal
import com.pocket4d.mobile.data.RemoteDirEntry
import com.pocket4d.mobile.data.RemoteFileErrorKind
import com.pocket4d.mobile.data.RemoteFileException
import com.pocket4d.mobile.data.RemoteFileFormat
import com.pocket4d.mobile.data.RemoteFilePathAttachment
import com.pocket4d.mobile.data.RemoteFileTransfer
import com.pocket4d.mobile.data.RemoteImageAttachment
import com.pocket4d.mobile.data.RemotePinnedOutput
import com.pocket4d.mobile.data.RemoteReadFileResult
import com.pocket4d.mobile.data.RemoteSharedWorkspaceInfo
import com.pocket4d.mobile.data.RemoteThreadIndexRow
import com.pocket4d.mobile.data.RemoteThreadSummary
import com.pocket4d.mobile.data.RemoteUploadPurpose
import com.pocket4d.mobile.data.SavedDownloadResult
import com.pocket4d.mobile.data.P4dThemePreference
import com.pocket4d.mobile.data.SequencedTranscriptItem
import com.pocket4d.mobile.data.SubscribeThreadIndexResult
import com.pocket4d.mobile.data.SubscribeThreadResult
import com.pocket4d.mobile.data.ThreadIndexView
import com.pocket4d.mobile.data.ThreadKey
import com.pocket4d.mobile.data.ThreadOriginGroup
import com.pocket4d.mobile.data.ThreadRef
import com.pocket4d.mobile.data.ThreadRunState
import com.pocket4d.mobile.data.ThreadScrollAnchor
import com.pocket4d.mobile.data.ThreadStatusFilter
import com.pocket4d.mobile.data.ToolCallRecord
import com.pocket4d.mobile.data.ToolPayload
import com.pocket4d.mobile.data.TranscriptItem
import com.pocket4d.mobile.data.UpdateCheckResult
import com.pocket4d.mobile.data.UpdateSource
import com.pocket4d.mobile.service.P4dNotificationHelper
import com.pocket4d.mobile.service.P4dRelayForegroundService
import com.pocket4d.mobile.ui.MobileMessageQueueState
import com.pocket4d.mobile.ui.OptimisticDraftSendLogic
import com.pocket4d.mobile.ui.P4dHomeTab
import com.pocket4d.mobile.ui.P4dToast
import com.pocket4d.mobile.ui.P4dToastKind
import com.pocket4d.mobile.ui.PinToggleAction
import com.pocket4d.mobile.ui.QueuedMobileMessage
import com.pocket4d.mobile.ui.nextPinToggleAction
import com.pocket4d.mobile.ui.threadQueueKey
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import org.json.JSONArray
import org.json.JSONObject
import java.io.File
import java.net.ConnectException
import java.net.SocketTimeoutException
import java.net.UnknownHostException
import java.util.TreeMap
import java.util.UUID
import java.util.concurrent.atomic.AtomicLong
import java.util.concurrent.atomic.AtomicReference
import javax.net.ssl.SSLException

sealed class P4dRoute {
    data object Home : P4dRoute()
    data object Pairing : P4dRoute()
    data class ThreadDetail(
        val hostId: String,
        val threadId: String,
        val sharedWorkspaceId: String? = null,
    ) : P4dRoute()
}

enum class HomeBoardMode(val label: String) {
    MAIN("主会话"),
    ALL("全部会话"),
    AUTOMATION("定时自动"),
    UNCLASSIFIED("来源未确认"),
    DELEGATED("其他委派"),
}

enum class HomeBoardScope(val label: String) {
    ALL("全部"),
    RUNNING("进行中"),
    ATTENTION("待处理"),
}

data class HomeScrollAnchor(
    val hostId: String = "",
    val workspaceId: String? = null,
    val harness: String? = null,
    val boardMode: HomeBoardMode = HomeBoardMode.MAIN,
    val boardScope: HomeBoardScope = HomeBoardScope.ALL,
    val attentionAllWorkspaces: Boolean = false,
    val anchorThreadId: String? = null,
    val anchorUpdatedAtMs: Long? = null,
    val firstVisibleIndex: Int = 0,
    val firstVisibleOffset: Int = 0,
    val loadedPages: Int = 1,
)

data class HomeUiState(
    val selectedWorkspaceId: String? = null,
    val selectedHarness: String? = null,
    val boardMode: HomeBoardMode = HomeBoardMode.MAIN,
    val boardScope: HomeBoardScope = HomeBoardScope.ALL,
    val attentionAllWorkspaces: Boolean = false,
    val workspaces: List<RemoteSharedWorkspaceInfo> = emptyList(),
    val capabilities: RemoteCapabilities? = null,
    val capabilitiesError: String? = null,
    val isRefreshingCapabilities: Boolean = false,
    val mainRows: List<RemoteThreadIndexRow> = emptyList(),
    val mainHasMore: Boolean = false,
    val indexRows: List<RemoteThreadIndexRow> = emptyList(),
    val attentionRows: List<RemoteThreadIndexRow> = emptyList(),
    val attentionNextCursor: String? = null,
    val attentionHasMore: Boolean = false,
    val attentionIsLoading: Boolean = false,
    val attentionIsLoadingMore: Boolean = false,
    val attentionError: String? = null,
    val attentionThreadCount: Int = 0,
    val attentionCountIsExact: Boolean = true,
    val unclassifiedCount: Int = 0,
    val automationCount: Int = 0,
    val nextCursor: String? = null,
    val hasMore: Boolean = false,
    val isLegacyHost: Boolean = false,
    val isRefreshing: Boolean = false,
    val isLoadingMore: Boolean = false,
    val isCreatingThread: Boolean = false,
    val isRestoringAnchor: Boolean = false,
    val pendingAnchorThreadId: String? = null,
    val pendingAnchorIndex: Int? = null,
    val pendingAnchorOffset: Int = 0,
    val pendingAnchorIsBackgroundAdjust: Boolean = false,
    val errorMessage: String? = null,
) {
    val threads: List<RemoteThreadSummary> get() = indexRows.map { it.summary }
}

data class SearchUiState(
    val query: String = "",
    val selectedHarness: String? = null,
    val selectedWorkspaceId: String? = null,
    val results: List<RemoteThreadIndexRow> = emptyList(),
    val nextCursor: String? = null,
    val hasMore: Boolean = false,
    val isSearching: Boolean = false,
    val isLoadingMore: Boolean = false,
    val errorMessage: String? = null,
)

data class PairingUiState(
    val codeInput: String = "",
    val previewedCode: String? = null,
    val isPreviewLoading: Boolean = false,
    val isEnrolling: Boolean = false,
    val preview: InvitePreview? = null,
    val errorMessage: String? = null,
)

data class SubSessionChildrenPage(
    val rows: List<RemoteThreadIndexRow> = emptyList(),
    val nextCursor: String? = null,
    val hasMore: Boolean = false,
    val isLoading: Boolean = false,
    val errorMessage: String? = null,
    val loadedPages: Int = 1,
)

enum class SubSessionFilterMode(val label: String) {
    ALL("全部子会话"),
    ATTENTION("待处理"),
    AUTOMATION("定时与自动"),
}

interface AutomationAnchorSink {
    fun onVisible(threadId: String?, updatedAtMs: Long?, firstVisibleIndex: Int, firstVisibleOffset: Int)
    fun onUserScrollStateChanged(isDragging: Boolean)
    fun onClearPendingAnchor()
}

data class SubSessionsState(
    val isOpen: Boolean = false,
    val rootHostId: String = "",
    val rootThreadId: String = "",
    val rootTitle: String = "",
    val rootWorkspaceId: String? = null,
    val rootPathComplete: Boolean = true,
    val filterMode: SubSessionFilterMode = SubSessionFilterMode.ALL,
    val childrenByParent: Map<String, SubSessionChildrenPage> = emptyMap(),
    val expandedParents: Set<String> = emptySet(),
    val automationRows: List<RemoteThreadIndexRow> = emptyList(),
    val automationNextCursor: String? = null,
    val automationHasMore: Boolean = false,
    val automationLoadedPages: Int = 1,
    val pendingAutomationAnchorThreadId: String? = null,
    val pendingAutomationAnchorOffset: Int = 0,
    val isLoadingAutomation: Boolean = false,
    val isLoadingMoreAutomation: Boolean = false,
    val automationError: String? = null,
    val isLegacyIncomplete: Boolean = false,
    val legacyNextCursor: String? = null,
    val legacyHasMore: Boolean = false,
    val isLoadingMoreLegacy: Boolean = false,
    val legacyScannedPages: Int = 1,
    val legacyScannedThreads: List<RemoteThreadSummary> = emptyList(),
    val automationAnchorSink: AutomationAnchorSink? = null,
)

data class FilesDrawerState(
    val currentPath: String = "",
    val entries: List<RemoteDirEntry> = emptyList(),
    val isLoadingDir: Boolean = false,
    val changes: List<RemoteChangeSummary> = emptyList(),
    val isLoadingChanges: Boolean = false,
    val errorMessage: String? = null,
)

data class FileViewerUiState(
    val isOpen: Boolean = false,
    val viewerGen: Long = 0L,
    val hostId: String = "",
    val sharedWorkspaceId: String = "",
    val relativePath: String = "",
    val displayNameOverride: String? = null,
    val siblingPaths: List<String> = emptyList(),
    val isLoading: Boolean = false,
    val receivedBytes: Long = 0L,
    val totalBytes: Long = 0L,
    val cachedFile: CachedRemoteFile? = null,
    val legacyPreview: RemoteReadFileResult? = null,
    val legacyFormat: RemoteFileFormat? = null,
    val textPreviewLimitBytes: Int = RemoteFileTransfer.DEFAULT_TEXT_PREVIEW_BYTES,
    val error: RemoteFileException? = null,
    val isSavingDownload: Boolean = false,
    val saveWrittenBytes: Long = 0L,
    val saveTotalBytes: Long = 0L,
    val isSharing: Boolean = false,
    val savedResult: SavedDownloadResult? = null,
)

sealed class AppUpdateUiState {
    data object Idle : AppUpdateUiState()
    data object Checking : AppUpdateUiState()
    data object UpToDate : AppUpdateUiState()
    data class Available(val release: AndroidReleaseInfo) : AppUpdateUiState()
    data class Downloading(
        val release: AndroidReleaseInfo,
        val progress: Float,
        val downloadedBytes: Long,
        val totalBytes: Long,
    ) : AppUpdateUiState()
    data class Verifying(val release: AndroidReleaseInfo) : AppUpdateUiState()
    data class ReadyToInstall(
        val release: AndroidReleaseInfo,
        val apkFile: File,
        val needsUnknownSourcesPermission: Boolean,
    ) : AppUpdateUiState()
    data class Error(
        val message: String,
        val failedRelease: AndroidReleaseInfo? = null,
    ) : AppUpdateUiState()
}

data class ThreadDetailUiState(
    val hostId: String = "",
    val threadId: String = "",
    val detailSessionRevision: Long = 0L,
    val sharedWorkspaceId: String? = null,
    val subscriptionId: Long? = null,
    val connectionEpoch: Long = 0L,
    val summary: RemoteThreadSummary? = null,
    val detailStack: List<ThreadRef> = emptyList(),
    val pathComplete: Boolean = true,
    val pathLoadFailed: Boolean = false,
    val pathTruncatedAtLimit: Boolean = false,
    val isLoadingPath: Boolean = false,
    val rootRollup: RemoteThreadIndexRow? = null,
    val rootRollupIncomplete: Boolean = false,
    val items: List<SequencedTranscriptItem> = emptyList(),
    val pendingInteractions: List<PendingInteractionRef> = emptyList(),
    val pendingContextProposals: List<RemoteContextProposal> = emptyList(),
    val pinnedOutputs: List<RemotePinnedOutput> = emptyList(),
    val isUpdatingPin: Boolean = false,
    val isLocatingPinnedOutput: Boolean = false,
    val pinnedJumpTargetSeq: Long? = null,
    val pinnedJumpHighlightItemId: String? = null,
    val pinnedJumpRequestId: Long = 0L,
    val hasMoreHistory: Boolean = false,
    val isLoading: Boolean = false,
    val isLoadingOlder: Boolean = false,
    val isLocatingPending: Boolean = false,
    val pendingLocateTargetSeq: Long? = null,
    val pendingLocateExhausted: Boolean = false,
    val anchorTargetSeq: Long? = null,
    val anchorTargetOffset: Int = 0,
    val isRestoringAnchor: Boolean = false,
    val anchorRestoreExhausted: Boolean = false,
    val isSending: Boolean = false,
    val isResolvingInteractionId: String? = null,
    val isResolvingProposalId: String? = null,
    val isAccessRevokedOrInaccessible: Boolean = false,
    val errorMessage: String? = null,
    val capabilities: RemoteCapabilities? = null,
    val capabilitiesError: String? = null,
    val isRefreshingCapabilities: Boolean = false,
) {
    val isSubSession: Boolean
        get() = detailStack.size > 1 || (!pathComplete && !pathLoadFailed) || (summary?.isMarkedDelegated == true)

    val depth: Int
        get() = (detailStack.size - 1).coerceAtLeast(if (isSubSession) 1 else 0)
}

class P4dViewModel(application: Application) : AndroidViewModel(application) {
    private val app = application as P4dApplication
    val hostStore = app.hostStore

    val hosts: StateFlow<List<PairedHostRecord>> = hostStore.hosts
    val selectedHostId: StateFlow<String?> = hostStore.selectedHostId
    val hostStatuses: StateFlow<Map<String, HostConnectionStatus>> = P4dRelayForegroundService.hostStatuses

    private val uiPrefs = application.applicationContext.getSharedPreferences("p4d_ui_prefs", Context.MODE_PRIVATE)

    private val _themePreference = MutableStateFlow(
        P4dThemePreference.fromWire(uiPrefs.getString(KEY_THEME_PREF, null))
    )
    val themePreference: StateFlow<P4dThemePreference> = _themePreference.asStateFlow()

    private val _savedDownloadsCount = MutableStateFlow(uiPrefs.getInt(KEY_SAVED_DOWNLOADS_COUNT, 0))
    val savedDownloadsCount: StateFlow<Int> = _savedDownloadsCount.asStateFlow()

    private val _route = MutableStateFlow<P4dRoute>(
        if (hostStore.currentHosts().isEmpty()) P4dRoute.Pairing else P4dRoute.Home
    )
    val route: StateFlow<P4dRoute> = _route.asStateFlow()

    private val _activeHomeTab = MutableStateFlow(restoreHomeTab())
    val activeHomeTab: StateFlow<P4dHomeTab> = _activeHomeTab.asStateFlow()

    private val _homeState = MutableStateFlow(restoreInitialHomeState())
    val homeState: StateFlow<HomeUiState> = _homeState.asStateFlow()

    private val _searchState = MutableStateFlow(SearchUiState())
    val searchState: StateFlow<SearchUiState> = _searchState.asStateFlow()

    private val _pairingState = MutableStateFlow(PairingUiState())
    val pairingState: StateFlow<PairingUiState> = _pairingState.asStateFlow()

    private val _threadState = MutableStateFlow(ThreadDetailUiState())
    val threadState: StateFlow<ThreadDetailUiState> = _threadState.asStateFlow()

    private val _subSessionsState = MutableStateFlow(SubSessionsState())
    val subSessionsState: StateFlow<SubSessionsState> = _subSessionsState.asStateFlow()

    private val _filesState = MutableStateFlow(FilesDrawerState())
    val filesState: StateFlow<FilesDrawerState> = _filesState.asStateFlow()

    private val _fileViewerState = MutableStateFlow(FileViewerUiState())
    val fileViewerState: StateFlow<FileViewerUiState> = _fileViewerState.asStateFlow()

    private val _pinnedThreadIds = MutableStateFlow(migrateInitialPins())
    val pinnedThreadIds: StateFlow<Set<String>> = _pinnedThreadIds.asStateFlow()

    private val _archivedThreadIds = MutableStateFlow(
        uiPrefs.getStringSet(KEY_ARCHIVED_THREADS, emptySet()).orEmpty().toSet()
    )
    val archivedThreadIds: StateFlow<Set<String>> = _archivedThreadIds.asStateFlow()

    private val _manualUnreadThreadIds = MutableStateFlow(
        uiPrefs.getStringSet(KEY_MANUAL_UNREAD_THREADS, emptySet()).orEmpty().toSet()
    )
    val manualUnreadThreadIds: StateFlow<Set<String>> = _manualUnreadThreadIds.asStateFlow()

    private val _manualReadThreadIds = MutableStateFlow(
        uiPrefs.getStringSet(KEY_MANUAL_READ_THREADS, emptySet()).orEmpty().toSet()
    )
    val manualReadThreadIds: StateFlow<Set<String>> = _manualReadThreadIds.asStateFlow()

    private val _inlineSubSessions = MutableStateFlow<Map<String, SubSessionChildrenPage>>(emptyMap())
    val inlineSubSessions: StateFlow<Map<String, SubSessionChildrenPage>> = _inlineSubSessions.asStateFlow()

    private val _searchHistory = MutableStateFlow(
        uiPrefs.getString("search_history", "").orEmpty()
            .split('\n')
            .map { it.trim() }
            .filter { it.isNotEmpty() }
    )
    val searchHistory: StateFlow<List<String>> = _searchHistory.asStateFlow()

    private val _draftsByThread = MutableStateFlow<Map<ThreadKey, String>>(emptyMap())
    val draftsByThread: StateFlow<Map<ThreadKey, String>> = _draftsByThread.asStateFlow()
    private val draftVersionByThread = HashMap<ThreadKey, Long>()

    // WO-198: Per-thread FIFO message queue + manual-stop auto-dequeue pause state
    private val _messageQueueState = MutableStateFlow(MobileMessageQueueState())
    val messageQueueState: StateFlow<MobileMessageQueueState> = _messageQueueState.asStateFlow()
    private val lastObservedRunStateByThread = HashMap<String, ThreadRunState>()

    private val _pendingAttachmentsByThread =
        MutableStateFlow<Map<ThreadKey, List<PendingLocalAttachment>>>(emptyMap())
    val pendingAttachmentsByThread: StateFlow<Map<ThreadKey, List<PendingLocalAttachment>>> =
        _pendingAttachmentsByThread.asStateFlow()

    private val _composerAttachmentErrorByThread = MutableStateFlow<Map<ThreadKey, String>>(emptyMap())
    val composerAttachmentErrorByThread: StateFlow<Map<ThreadKey, String>> =
        _composerAttachmentErrorByThread.asStateFlow()

    private val attachmentUploadJobs = HashMap<String, Pair<ThreadKey, Job>>()

    private val scrollAnchorsByThread = LinkedHashMap<ThreadKey, ThreadScrollAnchor>().apply {
        putAll(restorePersistedScrollAnchors())
    }
    private var homeScrollAnchor: HomeScrollAnchor = restorePersistedHomeScrollAnchor()
    private var pendingColdStartHomeAnchor: HomeScrollAnchor? = computeInitialColdStartHomeAnchor(homeScrollAnchor)
    private var indexRefreshPendingAfterColdAnchor = false
    private var coldAnchorContinuationJob: Job? = null
    private var scrollAnchorPersistJob: Job? = null
    private var homeAnchorPersistJob: Job? = null
    private var legacyScanPollPending = false
    private var automationPollPending = false
    // P2-R12-05 / P2-R13-02 / P2-R13-03: In-memory visible reading anchor & drag state for the
    // open SubSessionsSheet Automation tab (never overwritten during pending scroll restore).
    private var automationAnchorThreadId: String? = null
    private var automationAnchorUpdatedAtMs: Long? = null
    private var automationAnchorOffset: Int = 0
    private var automationUserDragging: Boolean = false
    private val automationAnchorSink = object : AutomationAnchorSink {
        override fun onVisible(
            threadId: String?,
            updatedAtMs: Long?,
            firstVisibleIndex: Int,
            firstVisibleOffset: Int,
        ) {
            if (_subSessionsState.value.pendingAutomationAnchorThreadId != null) return
            automationAnchorThreadId = threadId?.takeIf { it.isNotBlank() }
            automationAnchorUpdatedAtMs = updatedAtMs?.takeIf { it > 0L }
            automationAnchorOffset = firstVisibleOffset.coerceAtLeast(0)
        }

        override fun onUserScrollStateChanged(isDragging: Boolean) {
            automationUserDragging = isDragging
            if (isDragging && _subSessionsState.value.pendingAutomationAnchorThreadId != null) {
                _subSessionsState.update {
                    it.copy(
                        pendingAutomationAnchorThreadId = null,
                        pendingAutomationAnchorOffset = 0,
                    )
                }
            }
        }

        override fun onClearPendingAnchor() {
            if (_subSessionsState.value.pendingAutomationAnchorThreadId != null) {
                _subSessionsState.update {
                    it.copy(
                        pendingAutomationAnchorThreadId = null,
                        pendingAutomationAnchorOffset = 0,
                    )
                }
            }
        }
    }

    private val _toast = MutableStateFlow<P4dToast?>(null)
    val toast: StateFlow<P4dToast?> = _toast.asStateFlow()

    // WO-206: Monotonic job/generation tracking for live capabilities refresh
    private val refreshCapabilitiesOpGen = AtomicLong(0L)
    private var refreshCapabilitiesJob: Job? = null

    // WO-199 / WO-203: Android in-app one-tap self-update state & mirror source preference
    val currentAppVersion: String = AppUpdater.readCurrentVersionName(app)
    private val _updateSource = MutableStateFlow(
        UpdateSource.fromWire(uiPrefs.getString(KEY_UPDATE_SOURCE, null))
    )
    val updateSource: StateFlow<UpdateSource> = _updateSource.asStateFlow()
    private val _appUpdateState = MutableStateFlow<AppUpdateUiState>(AppUpdateUiState.Idle)
    val appUpdateState: StateFlow<AppUpdateUiState> = _appUpdateState.asStateFlow()
    private val appUpdateOpGen = AtomicLong(0L)
    private var appUpdateJob: Job? = null

    // P1-R2-11 / P1-R3-02 / P1-R5-02: Capabilities strictly isolated by (hostId, epoch, capGen, wsId)
    // so same-epoch disconnect events (`connected=false, epoch=last_epoch`) still invalidate in-flight caps!
    private data class CapabilityScopeKey(
        val hostId: String,
        val connectionEpoch: Long,
        val capGen: Long,
        val sharedWorkspaceId: String?,
    )

    private data class CachedCapabilitiesEntry(
        val caps: RemoteCapabilities,
        val liveEpoch: Long,
        val scopeReqGen: Long = 0L,
    )

    private val capabilityCache = HashMap<CapabilityScopeKey, CachedCapabilitiesEntry>()
    private val hostCapabilityGen = java.util.concurrent.ConcurrentHashMap<String, AtomicLong>()
    // P1-R11-01: Per-(hostId, sharedWorkspaceId) monotonic request gen + high-water mark so an
    // earlier Home/auxiliary capability response NEVER overwrites a newer Detail calibration's
    // success OR failure in shared `capabilityCache` / `_homeState`, without spuriously failing
    // an in-flight Detail query when an auxiliary query starts concurrently!
    private val capabilityScopeReqGens = java.util.concurrent.ConcurrentHashMap<Pair<String, String?>, AtomicLong>()
    private val capabilityScopeMinAllowedGen = java.util.concurrent.ConcurrentHashMap<Pair<String, String?>, Long>()
    // P1-R7-01 / P1-R8-01: Tracks ONLY epochs that have ALREADY completed `handleHostStateChanged(connected=true)`
    // reconnect calibration (cleared on disconnect/revocation/remove); NEVER pre-written before calibration!
    private val lastConnectedHostEpoch = java.util.concurrent.ConcurrentHashMap<String, Long>()

    // P1-R2-02 / P1-R3-05: Per-request isolated stream buffers (active thread + background deep-link)
    private class PendingStreamBuffer {
        val events = ArrayDeque<MobileBridgeEvent.ThreadStreamEvent>()
        var overflowed = false
    }

    private data class DeepLinkBufferSlot(
        val navGen: Long,
        val hostId: String,
        val threadId: String,
        val buffer: PendingStreamBuffer,
    )

    private val transcriptBySeq = TreeMap<Long, SequencedTranscriptItem>()
    private var isSnapshotReady = false
    private var pendingSubBuffer: Pair<Long, PendingStreamBuffer>? = null
    private var deepLinkPreBuffer: DeepLinkBufferSlot? = null

    // P1-R3-04: Tracks whether initial open setup (ancestry path + scroll/pending locate) is still pending
    private var detailInitialInitPending = false
    private var detailTargetInteractionId: String? = null
    private var homeLoadedPages = 1
    private var attentionLoadedPages = 1
    // P2-R9-02: Tracks whether `listSharedWorkspaces` has committed metadata for the currently selected host
    private var workspacesLoadedForHostId: String? = null

    // Monotonic generation counters (`P1-R3-05`: unified `navigationGen` across normal nav & deep links)
    private val navigationGen = AtomicLong(0L)
    private val openGenerationCounter = AtomicLong(0L)
    private val detailSessionRevisionCounter = AtomicLong(0L)
    private val detailCapabilitiesReqGen = AtomicLong(0L)
    private val contextProposalsReqGen = AtomicLong(0L)
    private val pinnedOutputsReqGen = AtomicLong(0L)
    private val pinnedOutputsEventSeq = AtomicLong(0L)
    private val pinnedJumpRequestCounter = AtomicLong(0L)
    private val homeUserScrollGen = AtomicLong(0L)
    private val threadSubscribeReqGen = AtomicLong(0L)
    private val homeRefreshCounter = AtomicLong(0L)
    private val attentionRefreshCounter = AtomicLong(0L)
    private val attentionLoadMoreReqGen = AtomicLong(0L)
    private val searchRefreshCounter = AtomicLong(0L)
    private val subSessionsGen = AtomicLong(0L)
    private val automationReqGen = AtomicLong(0L)
    private val filesGen = AtomicLong(0L)
    private val filesDirReqGen = AtomicLong(0L)
    private val changesReqGen = AtomicLong(0L)
    private val fileViewerGen = AtomicLong(0L)
    private val indexSubGen = AtomicLong(0L)
    private val pairingPreviewGen = AtomicLong(0L)

    // Structured job handles
    private var activeThreadSubscribeJob: Job? = null
    private var detailCapabilitiesJob: Job? = null
    private var contextProposalsJob: Job? = null
    private var pinnedOutputsJob: Job? = null
    private var locatePinnedOutputJob: Job? = null
    private var deepLinkJob: Job? = null
    private var olderHistoryJob: Job? = null
    private var locatePendingJob: Job? = null
    private var anchorRestoreJob: Job? = null
    private var threadPathJob: Job? = null
    private var homeRefreshJob: Job? = null
    private var homeLoadMoreJob: Job? = null
    private var attentionRefreshJob: Job? = null
    private var attentionLoadMoreJob: Job? = null
    private var searchDebounceJob: Job? = null
    private var searchLoadMoreJob: Job? = null
    private var createThreadJob: Job? = null
    private var transcriptRecoveryJob: Job? = null
    private var filesDirJob: Job? = null
    private var changesJob: Job? = null
    private var subSessionsPollJob: Job? = null
    private var legacySheetScanJob: Job? = null
    private var automationSheetJob: Job? = null
    private var automationSheetLoadMoreJob: Job? = null
    private val subSessionChildrenJobs = HashMap<String, Job>()
    private val subSessionChildReqGens = HashMap<String, AtomicLong>()
    // P2-R9-05: Per-parent 5s poll coalescing so slow deep refreshes are never starved by the poller!
    private val subSessionChildPollPending = HashSet<String>()
    private val indexInvalidationJobs = HashMap<String, Job>()

    private var fileTransferJob: Job? = null
    private var fileSaveJob: Job? = null
    private var fileShareJob: Job? = null
    private var pendingSafRequest: Pair<Long, CachedRemoteFile>? = null

    private data class ActiveIndexSub(
        val hostId: String,
        val subscriptionId: Long,
        val connectionEpoch: Long,
    )

    private val indexSubMutex = Mutex()
    private var activeIndexSub: ActiveIndexSub? = null

    private val cleanupScope = CoroutineScope(SupervisorJob() + Dispatchers.IO)

    init {
        // P1-R4-04: Capture startup navigationGen BEFORE launching init coroutine so an explicit
        // cold-start notification deep link ALWAYS wins over historical thread auto-restore!
        val startupNavGen = navigationGen.get()
        viewModelScope.launch {
            runCatching { PeerClient.ensureInitialized(app) }
            if (hostStore.currentHosts().isNotEmpty()) {
                P4dRelayForegroundService.startOrSync(app)
                // Restore last opened thread on process recreation ONLY if no explicit deep link or
                // user navigation has already been queued (`P1-R4-04`)!
                val restoredHost = uiPrefs.getString(KEY_LAST_DETAIL_HOST, null)
                val restoredThread = uiPrefs.getString(KEY_LAST_DETAIL_THREAD, null)
                val restoredWs = uiPrefs.getString(KEY_LAST_DETAIL_WS, null)
                val noExplicitNavigation = navigationGen.get() == startupNavGen &&
                    deepLinkJob?.isActive != true &&
                    _route.value is P4dRoute.Home
                if (noExplicitNavigation &&
                    !restoredHost.isNullOrBlank() &&
                    !restoredThread.isNullOrBlank() &&
                    hostStore.findHost(restoredHost) != null
                ) {
                    refreshHome()
                    // Re-check after refreshHome() kickoff (synchronously still before any suspension)
                    if (navigationGen.get() == startupNavGen && deepLinkJob?.isActive != true) {
                        openThreadInternal(
                            hostId = restoredHost,
                            threadId = restoredThread,
                            sharedWorkspaceId = restoredWs,
                            knownStack = null,
                            knownTitle = null,
                        )
                    }
                } else if (_route.value is P4dRoute.Home && deepLinkJob?.isActive != true) {
                    refreshHome()
                }
            }
        }
        observeServiceEvents()
        observeDroppedEvents()
        // WO-199: One non-blocking silent update check on startup
        checkForAppUpdate(manual = false)
    }

    // -----------------------------------------------------------------------
    // Scoped Capabilities Cache (`P1-R2-11`, `P1-R3-02`, `P1-R4-02`)
    // -----------------------------------------------------------------------

    private fun currentHostEpoch(hostId: String): Long =
        hostStatuses.value[hostId]?.connectionEpoch ?: 0L

    private fun currentHostCapGen(hostId: String): Long =
        hostCapabilityGen.getOrPut(hostId) { AtomicLong(0L) }.get()

    private fun bumpHostCapGen(hostId: String): Long =
        hostCapabilityGen.getOrPut(hostId) { AtomicLong(0L) }.incrementAndGet()

    private fun scopeCapReqGenFor(hostId: String, sharedWorkspaceId: String?): AtomicLong =
        capabilityScopeReqGens.getOrPut(hostId to sharedWorkspaceId) { AtomicLong(0L) }

    private fun advanceCapabilityScopeHighWater(hostId: String, sharedWorkspaceId: String?, minGen: Long) {
        val scope = hostId to sharedWorkspaceId
        val prev = capabilityScopeMinAllowedGen[scope] ?: 0L
        if (minGen > prev) {
            capabilityScopeMinAllowedGen[scope] = minGen
        }
    }

    private fun getCachedCapabilities(hostId: String, sharedWorkspaceId: String?): RemoteCapabilities? {
        if (hostStatuses.value[hostId]?.connected == false) return null
        return capabilityCache[CapabilityScopeKey(hostId, currentHostEpoch(hostId), currentHostCapGen(hostId), sharedWorkspaceId)]?.caps
    }

    /**
     * P1-R8-01: Returns cached capabilities ONLY when the entry's verified Rust `liveEpoch`
     * strictly matches [requiredLiveEpoch], preventing E1 cached caps from ever leaking into E2
     * when ForegroundService's async `hostStatuses` has not yet delivered the E2 connected event!
     */
    private fun getCachedCapabilitiesForLiveEpoch(
        hostId: String,
        sharedWorkspaceId: String?,
        requiredLiveEpoch: Long,
    ): RemoteCapabilities? {
        if (hostStatuses.value[hostId]?.connected == false) return null
        val entry = capabilityCache[CapabilityScopeKey(hostId, currentHostEpoch(hostId), currentHostCapGen(hostId), sharedWorkspaceId)]
            ?: return null
        if (requiredLiveEpoch > 0L && entry.liveEpoch != requiredLiveEpoch) return null
        return entry.caps
    }

    /**
     * Protocol-level host feature probe (e.g. `supportsThreadIndex` / `supportsThreadIndexEvents`)
     * strictly isolated by current connection epoch & capability generation (`P1-R4-02` / `P1-R5-02`).
     */
    private fun getHostProtocolCapabilities(hostId: String): RemoteCapabilities? {
        if (hostStatuses.value[hostId]?.connected == false) return null
        val epoch = currentHostEpoch(hostId)
        val capGen = currentHostCapGen(hostId)
        return capabilityCache.entries.firstOrNull { (k, _) ->
            k.hostId == hostId && k.connectionEpoch == epoch && k.capGen == capGen
        }?.value?.caps
    }

    /**
     * Queries live Rust connection status BEFORE and AFTER `get_capabilities` (without swallowing
     * `CancellationException` or null/error status) and enforces `(liveEpoch, serviceEpoch, capGen,
     * authGen)` strictly at the return boundary (`P1-R6-01`): stale E1 responses NEVER leak into E2!
     */
    private suspend fun fetchAndStoreScopedCapabilities(
        hostId: String,
        sharedWorkspaceId: String?,
        expectedDetailCapReqGen: Long? = null,
        forceRefresh: Boolean = false,
        preserveExistingOnFailure: Boolean = false,
        updateHomeWhenUnfiltered: Boolean = false,
    ): Result<RemoteCapabilities> {
        val preLiveStatus = try {
            PeerClient.hostConnectionStatus(hostId)
        } catch (e: CancellationException) {
            throw e
        } catch (t: Throwable) {
            return Result.failure(t)
        }
        if (!preLiveStatus.connected) {
            return Result.failure(IllegalStateException("主机当前未连接，已忽略能力请求"))
        }
        val reqLiveEpoch = preLiveStatus.connectionEpoch
        val reqServiceEpoch = currentHostEpoch(hostId)
        val reqAuthGen = RemoteFileTransfer.currentHostAuthGeneration(hostId)
        val reqCapGen = currentHostCapGen(hostId)
        val reqScopeGen = scopeCapReqGenFor(hostId, sharedWorkspaceId).incrementAndGet()
        val startedConnected = hostStatuses.value[hostId]?.connected != false
        val res = try {
            Result.success(PeerClient.getCapabilities(hostId, sharedWorkspaceId, refresh = forceRefresh))
        } catch (e: CancellationException) {
            throw e
        } catch (t: Throwable) {
            if (forceRefresh && isUnsupportedRefreshFieldError(t)) {
                // WO-206 P1-2: Legacy host rejected unknown `refresh` field -> retry once with refresh = false
                try {
                    Result.success(PeerClient.getCapabilities(hostId, sharedWorkspaceId, refresh = false))
                } catch (ce: CancellationException) {
                    throw ce
                } catch (retryErr: Throwable) {
                    Result.failure(retryErr)
                }
            } else {
                Result.failure(t)
            }
        }
        val caps = res.getOrElse { err ->
            // P1-R11-01: If an owned Detail calibration genuinely fails, advance this scope's
            // high-water mark so any EARLIER in-flight Home/auxiliary response (`reqScopeGen < this`)
            // can neither pollute `capabilityCache` nor revive older permissive caps!
            // WO-206: For manual/background capability refresh, preserve existing usable cache on
            // transient network errors (only purge if auth/visibility was revoked).
            if (!preserveExistingOnFailure || isAuthOrVisibilityRevokedError(err)) {
                if (expectedDetailCapReqGen != null && detailCapabilitiesReqGen.get() == expectedDetailCapReqGen) {
                    advanceCapabilityScopeHighWater(hostId, sharedWorkspaceId, reqScopeGen)
                    capabilityCache.entries.removeAll { (k, v) ->
                        k.hostId == hostId && k.sharedWorkspaceId == sharedWorkspaceId && v.scopeReqGen < reqScopeGen
                    }
                }
            }
            return Result.failure(err)
        }
        val postLiveStatus = try {
            PeerClient.hostConnectionStatus(hostId)
        } catch (e: CancellationException) {
            throw e
        } catch (t: Throwable) {
            return Result.failure(t)
        }
        if (!postLiveStatus.connected || postLiveStatus.connectionEpoch != reqLiveEpoch) {
            return Result.failure(IllegalStateException("主机连接已断开或已换代，已忽略过期能力响应"))
        }
        val stored = storeScopedCapabilities(
            hostId = hostId,
            expectedServiceEpoch = reqServiceEpoch,
            expectedLiveEpoch = reqLiveEpoch,
            expectedCapGen = reqCapGen,
            expectedScopeReqGen = reqScopeGen,
            sharedWorkspaceId = sharedWorkspaceId,
            expectedAuthGen = reqAuthGen,
            startedConnected = startedConnected,
            caps = caps,
            expectedDetailCapReqGen = expectedDetailCapReqGen,
            updateHomeWhenUnfiltered = updateHomeWhenUnfiltered,
        )
        if (stored) {
            return Result.success(caps)
        }
        // P1-R11-01 / P1-R12-01: When this request's OWN RPC & post-live-epoch check succeeded,
        // it was superseded ONLY by a newer same-epoch/same-capGen/same-authGen response already
        // stored in `capabilityCache`, AND (if detail-owned) `detailCapabilitiesReqGen` STILL
        // belongs to this request: adopt the strictly verified newer cached caps cleanly (writing
        // to `_threadState` ONLY under this request's detail ownership!).
        // - If THIS request's own RPC failed, we already returned failure above (NEVER falling back).
        // - If a newer Detail request failed, `highWater` invalidated older cache so `newerEntry` is absent.
        // - Non-detail callers (`expectedDetailCapReqGen == null`) STILL NEVER write `_threadState`.
        val connStillValid = currentHostEpoch(hostId) == reqServiceEpoch &&
            currentHostCapGen(hostId) == reqCapGen &&
            RemoteFileTransfer.currentHostAuthGeneration(hostId) == reqAuthGen &&
            !(startedConnected && hostStatuses.value[hostId]?.connected == false)
        val detailOwnerStillValid = expectedDetailCapReqGen == null ||
            detailCapabilitiesReqGen.get() == expectedDetailCapReqGen
        if (connStillValid && detailOwnerStillValid) {
            val highWater = capabilityScopeMinAllowedGen[hostId to sharedWorkspaceId] ?: 0L
            val newerEntry = capabilityCache[CapabilityScopeKey(hostId, reqServiceEpoch, reqCapGen, sharedWorkspaceId)]
            if (newerEntry != null &&
                newerEntry.scopeReqGen >= highWater &&
                (reqLiveEpoch == 0L || newerEntry.liveEpoch == reqLiveEpoch)
            ) {
                if (expectedDetailCapReqGen != null) {
                    applyVerifiedCapabilitiesToActiveDetail(
                        hostId = hostId,
                        sharedWorkspaceId = sharedWorkspaceId,
                        expectedLiveEpoch = reqLiveEpoch,
                        expectedDetailCapReqGen = expectedDetailCapReqGen,
                        caps = newerEntry.caps,
                    )
                }
                return Result.success(newerEntry.caps)
            }
        }
        return Result.failure(IllegalStateException("连接或授权代次已更新，已忽略过期能力响应"))
    }

    private fun applyVerifiedCapabilitiesToActiveDetail(
        hostId: String,
        sharedWorkspaceId: String?,
        expectedLiveEpoch: Long,
        expectedDetailCapReqGen: Long,
        caps: RemoteCapabilities,
    ) {
        if (detailCapabilitiesReqGen.get() != expectedDetailCapReqGen) return
        _threadState.update { st ->
            val epochMatchesDetail = (expectedLiveEpoch > 0L && st.connectionEpoch == expectedLiveEpoch) ||
                (expectedLiveEpoch == 0L && st.connectionEpoch == 0L)
            val accessibleActiveDetail = detailCapabilitiesReqGen.get() == expectedDetailCapReqGen &&
                _route.value is P4dRoute.ThreadDetail &&
                st.hostId == hostId &&
                st.sharedWorkspaceId == sharedWorkspaceId &&
                st.subscriptionId != null &&
                epochMatchesDetail &&
                !st.isLoading &&
                !st.isAccessRevokedOrInaccessible
            if (accessibleActiveDetail) {
                st.copy(capabilities = caps, capabilitiesError = null)
            } else st
        }
    }

    private fun storeScopedCapabilities(
        hostId: String,
        expectedServiceEpoch: Long,
        expectedLiveEpoch: Long,
        expectedCapGen: Long,
        expectedScopeReqGen: Long,
        sharedWorkspaceId: String?,
        expectedAuthGen: Long,
        startedConnected: Boolean,
        caps: RemoteCapabilities,
        expectedDetailCapReqGen: Long? = null,
        updateHomeWhenUnfiltered: Boolean = false,
    ): Boolean {
        val curServiceEpoch = currentHostEpoch(hostId)
        val scopeHighWater = capabilityScopeMinAllowedGen[hostId to sharedWorkspaceId] ?: 0L
        // P1-R8-01 / P1-R10-01 / P1-R11-01: Reject BEFORE touching `capabilityCache` or any UI state
        // if Service advanced past `expectedLiveEpoch`, capGen/authGen changed, a newer response or
        // Detail failure for this `(hostId, sharedWorkspaceId)` scope already committed
        // (`expectedScopeReqGen < scopeHighWater`), OR a detail request was superseded!
        if (curServiceEpoch != expectedServiceEpoch ||
            (expectedLiveEpoch > 0L && curServiceEpoch > expectedLiveEpoch) ||
            currentHostCapGen(hostId) != expectedCapGen ||
            RemoteFileTransfer.currentHostAuthGeneration(hostId) != expectedAuthGen ||
            (startedConnected && hostStatuses.value[hostId]?.connected == false) ||
            expectedScopeReqGen < scopeHighWater ||
            (expectedDetailCapReqGen != null && detailCapabilitiesReqGen.get() != expectedDetailCapReqGen)
        ) {
            return false
        }
        advanceCapabilityScopeHighWater(hostId, sharedWorkspaceId, expectedScopeReqGen)
        capabilityCache[CapabilityScopeKey(hostId, expectedServiceEpoch, expectedCapGen, sharedWorkspaceId)] =
            CachedCapabilitiesEntry(caps = caps, liveEpoch = expectedLiveEpoch, scopeReqGen = expectedScopeReqGen)
        // P1-R11-01: ONLY requests holding explicit, current ThreadDetail capability ownership
        // (`expectedDetailCapReqGen != null`, verified == `detailCapabilitiesReqGen.get()` above)
        // may write into `_threadState`! Home / auxiliary scope queries NEVER overwrite Detail!
        if (expectedDetailCapReqGen != null) {
            applyVerifiedCapabilitiesToActiveDetail(
                hostId = hostId,
                sharedWorkspaceId = sharedWorkspaceId,
                expectedLiveEpoch = expectedLiveEpoch,
                expectedDetailCapReqGen = expectedDetailCapReqGen,
                caps = caps,
            )
        }
        val homeMatchesScope = _homeState.value.selectedWorkspaceId == sharedWorkspaceId ||
            (updateHomeWhenUnfiltered && _homeState.value.selectedWorkspaceId == null)
        if (selectedHostId.value == hostId && homeMatchesScope) {
            _homeState.update { it.copy(capabilities = caps, capabilitiesError = null) }
        }
        return true
    }

    /**
     * WO-206: Bypasses in-memory capability cache, calls `PeerClient.getCapabilities(..., refresh = ...)`
     * (sending `refresh = true` only when `forceRefresh` is requested and the host has not advertised
     * lack of `live_catalog_refresh_v1`, with automatic one-shot `refresh = false` fallback for
     * legacy hosts), updates `capabilityCache` and `_homeState` / `_threadState`, and never wipes
     * existing usable capabilities on transient network error.
     */
    fun refreshCapabilities(
        hostId: String? = selectedHostId.value,
        sharedWorkspaceId: String? = null,
        forceRefresh: Boolean = true,
        showFeedbackToast: Boolean = false,
    ) {
        val targetHostId = hostId?.takeIf { it.isNotBlank() } ?: selectedHostId.value ?: return
        val opGen = refreshCapabilitiesOpGen.incrementAndGet()
        refreshCapabilitiesJob?.cancel()

        val activeDetail = _threadState.value
        val targetsActiveDetail = _route.value is P4dRoute.ThreadDetail &&
            activeDetail.hostId == targetHostId &&
            activeDetail.subscriptionId != null &&
            !activeDetail.isLoading &&
            !activeDetail.isAccessRevokedOrInaccessible
        val effectiveWsId = sharedWorkspaceId?.takeIf { it.isNotBlank() }
            ?: if (targetsActiveDetail) activeDetail.sharedWorkspaceId else _homeState.value.selectedWorkspaceId
        val detailMatchesScope = targetsActiveDetail && activeDetail.sharedWorkspaceId == effectiveWsId
        val detailCapReqGen = if (detailMatchesScope) detailCapabilitiesReqGen.incrementAndGet() else null
        val existingCaps = getCachedCapabilities(targetHostId, effectiveWsId)
            ?: getHostProtocolCapabilities(targetHostId)
            ?: (if (targetsActiveDetail) activeDetail.capabilities else null)
            ?: (if (selectedHostId.value == targetHostId) _homeState.value.capabilities else null)
        val shouldSendRefresh = forceRefresh && existingCaps?.supportsLiveCatalogRefresh != false

        if (selectedHostId.value == targetHostId) {
            _homeState.update { it.copy(isRefreshingCapabilities = true) }
        }
        if (targetsActiveDetail) {
            _threadState.update { st ->
                if (st.hostId == targetHostId) st.copy(isRefreshingCapabilities = true) else st
            }
        }

        refreshCapabilitiesJob = viewModelScope.launch {
            try {
                val result = fetchAndStoreScopedCapabilities(
                    hostId = targetHostId,
                    sharedWorkspaceId = effectiveWsId,
                    expectedDetailCapReqGen = detailCapReqGen,
                    forceRefresh = shouldSendRefresh,
                    preserveExistingOnFailure = true,
                    updateHomeWhenUnfiltered = true,
                )
                if (refreshCapabilitiesOpGen.get() != opGen) return@launch
                result.onSuccess { caps ->
                    if (showFeedbackToast) {
                        val harnessCount = caps.harnesses.size
                        val modelCount = caps.modelsByHarness.values.sumOf { it.size }
                        showToast(
                            text = "已刷新模型目录（$harnessCount 个引擎 · $modelCount 个模型）",
                            kind = P4dToastKind.Success,
                        )
                    }
                }.onFailure { err ->
                    val errMsg = err.message?.takeIf { it.isNotBlank() } ?: "刷新模型列表失败"
                    if (selectedHostId.value == targetHostId && _homeState.value.capabilities == null) {
                        _homeState.update { it.copy(capabilitiesError = errMsg) }
                    }
                    if (detailMatchesScope && _threadState.value.capabilities == null) {
                        _threadState.update { st ->
                            if (st.hostId == targetHostId && st.capabilities == null) {
                                st.copy(capabilitiesError = errMsg)
                            } else st
                        }
                    }
                    if (showFeedbackToast) {
                        showToast("刷新失败：$errMsg", P4dToastKind.Warning)
                    }
                }
            } finally {
                if (refreshCapabilitiesOpGen.get() == opGen) {
                    _homeState.update { it.copy(isRefreshingCapabilities = false) }
                    _threadState.update { it.copy(isRefreshingCapabilities = false) }
                }
            }
        }
    }

    private fun isUnsupportedRefreshFieldError(err: Throwable): Boolean {
        val code = (err as? PeerBridgeException)?.code?.trim()?.lowercase().orEmpty()
        if (code == "unknown_field" || code == "invalid_payload" || code == "invalid_input") {
            return true
        }
        val msg = err.message?.lowercase().orEmpty()
        return msg.contains("unknown_field") ||
            msg.contains("unknown field") ||
            msg.contains("invalid_payload")
    }

    /**
     * P1-R4-02 / P1-R5-02 / P1-R9-02: Bumps `hostCapabilityGen` (and `detailCapabilitiesReqGen`
     * when active detail belongs to [hostId]), clears cache & UI capability snapshots.
     */
    private fun clearHostCapabilities(hostId: String) {
        bumpHostCapGen(hostId)
        capabilityCache.keys.removeAll { it.hostId == hostId }
        if (_threadState.value.hostId == hostId) {
            detailCapabilitiesReqGen.incrementAndGet()
        }
        _threadState.update { st ->
            if (st.hostId == hostId) st.copy(capabilities = null, capabilitiesError = null) else st
        }
        if (selectedHostId.value == hostId) {
            _homeState.update { it.copy(capabilities = null, capabilitiesError = null) }
        }
    }

    private data class DetailCapsOutcome(
        val caps: RemoteCapabilities?,
        val superseded: Boolean,
        val errorMessage: String?,
    )

    /**
     * P1-R9-02: Monotonic ownership for ThreadDetail capability calibration so:
     * - A superseded/stale request NEVER overwrites a newer request's success with null or an error.
     * - A genuinely failing CURRENT request ALWAYS publishes `capabilitiesError` so the retry
     *   banner is visible and actionable!
     */
    private suspend fun fetchDetailCapabilitiesOwned(
        hostId: String,
        threadId: String,
        sharedWorkspaceId: String?,
        expectedOpenGen: Long,
    ): DetailCapsOutcome {
        val capReqGen = detailCapabilitiesReqGen.incrementAndGet()
        val startCapGen = currentHostCapGen(hostId)
        val startAuthGen = RemoteFileTransfer.currentHostAuthGeneration(hostId)
        val res = fetchAndStoreScopedCapabilities(
            hostId = hostId,
            sharedWorkspaceId = sharedWorkspaceId,
            expectedDetailCapReqGen = capReqGen,
        )
        val superseded = detailCapabilitiesReqGen.get() != capReqGen ||
            openGenerationCounter.get() != expectedOpenGen ||
            currentHostCapGen(hostId) != startCapGen ||
            RemoteFileTransfer.currentHostAuthGeneration(hostId) != startAuthGen ||
            _threadState.value.hostId != hostId ||
            _threadState.value.threadId != threadId
        if (superseded) {
            return DetailCapsOutcome(caps = null, superseded = true, errorMessage = null)
        }
        val caps = res.getOrNull()
        if (caps != null) {
            return DetailCapsOutcome(caps = caps, superseded = false, errorMessage = null)
        }
        val errMsg = res.exceptionOrNull()?.message ?: "获取权限配置失败"
        _threadState.update { st ->
            if (openGenerationCounter.get() == expectedOpenGen &&
                detailCapabilitiesReqGen.get() == capReqGen &&
                st.hostId == hostId &&
                st.threadId == threadId
            ) {
                st.copy(capabilities = null, capabilitiesError = errMsg)
            } else st
        }
        return DetailCapsOutcome(caps = null, superseded = false, errorMessage = errMsg)
    }

    /**
     * Unified sensitive-state purge for active ThreadDetail (`P1-R4-01` + `P1-R4-05`):
     * Shared by online `grant_changed` revocation, offline reconnect denial, and target-archived
     * `loadThreadPath` 404/403 so ALL operation states (`isSending`, `isResolvingInteractionId`,
     * openGen, detailSessionRevision, transcript, ancestry, rollup, files & sheets) reset cleanly!
     *
     * @return the newly incremented `openGenerationCounter` value.
     */
    private fun purgeActiveThreadDetailForInaccessibleOrRevoked(
        hostId: String,
        threadId: String,
        sharedWorkspaceId: String?,
        keepReloading: Boolean,
        errorMessage: String?,
        calledFromSubscribeJob: Boolean = false,
        calledFromPathJob: Boolean = false,
    ): Long {
        val nextOpenGen = openGenerationCounter.incrementAndGet()
        val nextRevision = detailSessionRevisionCounter.incrementAndGet()
        detailCapabilitiesReqGen.incrementAndGet()
        contextProposalsReqGen.incrementAndGet()
        pinnedOutputsReqGen.incrementAndGet()
        if (calledFromSubscribeJob) activeThreadSubscribeJob = null
        if (calledFromPathJob) threadPathJob = null
        cancelAllDetailBackgroundJobs()
        if (_subSessionsState.value.isOpen && _subSessionsState.value.rootHostId == hostId) {
            closeSubSessionsSheet()
        }
        if (_fileViewerState.value.isOpen && _fileViewerState.value.hostId == hostId) {
            closeFileViewer()
        }
        filesGen.incrementAndGet()
        filesDirReqGen.incrementAndGet()
        changesReqGen.incrementAndGet()
        unsubscribeActiveIfAny()

        transcriptBySeq.clear()
        pendingSubBuffer = null
        isSnapshotReady = false
        detailInitialInitPending = keepReloading
        detailTargetInteractionId = null
        _filesState.value = FilesDrawerState()

        val currentRefOnly = listOf(
            ThreadRef(
                hostId = hostId,
                threadId = threadId,
                sharedWorkspaceId = sharedWorkspaceId,
                title = null,
            )
        )
        _threadState.update { st ->
            if (st.hostId == hostId && st.threadId == threadId) {
                st.copy(
                    detailSessionRevision = nextRevision,
                    subscriptionId = null,
                    summary = null,
                    detailStack = currentRefOnly,
                    pathComplete = false,
                    pathLoadFailed = !keepReloading,
                    pathTruncatedAtLimit = false,
                    isLoadingPath = keepReloading,
                    rootRollup = null,
                    rootRollupIncomplete = false,
                    items = emptyList(),
                    pendingInteractions = emptyList(),
                    pendingContextProposals = emptyList(),
                    pinnedOutputs = emptyList(),
                    isUpdatingPin = false,
                    isLocatingPinnedOutput = false,
                    pinnedJumpTargetSeq = null,
                    pinnedJumpHighlightItemId = null,
                    hasMoreHistory = false,
                    isLoading = keepReloading,
                    isLoadingOlder = false,
                    isLocatingPending = false,
                    pendingLocateTargetSeq = null,
                    pendingLocateExhausted = false,
                    anchorTargetSeq = null,
                    anchorTargetOffset = 0,
                    isRestoringAnchor = false,
                    anchorRestoreExhausted = false,
                    isSending = false,
                    isResolvingInteractionId = null,
                    isResolvingProposalId = null,
                    isAccessRevokedOrInaccessible = !keepReloading,
                    capabilities = null,
                    capabilitiesError = null,
                    errorMessage = errorMessage,
                )
            } else st
        }
        return nextOpenGen
    }

    private fun isAuthOrVisibilityRevokedError(err: Throwable): Boolean {
        val code = (err as? PeerBridgeException)?.code?.lowercase().orEmpty()
        if (code in setOf(
                "permission_denied",
                "unauthorized",
                "forbidden",
                "grant_changed",
                "grant_expired",
                "not_found",
                "thread_not_found",
                "workspace_not_found",
                "revoked",
            )
        ) {
            return true
        }
        val msg = err.message?.lowercase().orEmpty()
        return msg.contains("permission_denied") ||
            msg.contains("unauthorized") ||
            msg.contains("grant_changed") ||
            msg.contains("grant_expired") ||
            msg.contains("not_found")
    }

    private fun cancelAllDetailBackgroundJobs() {
        activeThreadSubscribeJob?.cancel()
        activeThreadSubscribeJob = null
        detailCapabilitiesJob?.cancel()
        detailCapabilitiesJob = null
        contextProposalsJob?.cancel()
        contextProposalsJob = null
        pinnedOutputsJob?.cancel()
        pinnedOutputsJob = null
        locatePinnedOutputJob?.cancel()
        locatePinnedOutputJob = null
        transcriptRecoveryJob?.cancel()
        transcriptRecoveryJob = null
        olderHistoryJob?.cancel()
        olderHistoryJob = null
        locatePendingJob?.cancel()
        locatePendingJob = null
        anchorRestoreJob?.cancel()
        anchorRestoreJob = null
        threadPathJob?.cancel()
        threadPathJob = null
        filesDirJob?.cancel()
        filesDirJob = null
        changesJob?.cancel()
        changesJob = null
    }

    private fun syncThreadActionNotificationsForPending(
        hostId: String,
        threadId: String,
        pending: List<PendingInteractionRef>,
        maxVersionToCancel: Long? = null,
    ) {
        val hasApproval = pending.any { it.kind.equals("approval", ignoreCase = true) }
        val hasQuestion = pending.any { it.kind.equals("question", ignoreCase = true) }
        P4dNotificationHelper.syncThreadActionNotifications(
            context = app,
            hostId = hostId,
            threadId = threadId,
            hasPendingApproval = hasApproval,
            hasPendingQuestion = hasQuestion,
            maxVersionToCancel = maxVersionToCancel,
        )
    }

    // -----------------------------------------------------------------------
    // Theme, Pins (`P1-R1-15`), Drafts (`P1-R2-12`) & Persisted Entry / Scroll Anchors (`P2-R3-03`)
    // -----------------------------------------------------------------------

    private fun restoreHomeTab(): P4dHomeTab {
        val saved = uiPrefs.getString(KEY_ACTIVE_HOME_TAB, null)
        return P4dHomeTab.entries.firstOrNull { it.name == saved } ?: P4dHomeTab.Sessions
    }

    private fun restoreInitialHomeState(): HomeUiState {
        val savedWs = uiPrefs.getString(KEY_LAST_WORKSPACE_ID, null)?.takeIf { it.isNotBlank() }
        val savedHarness = uiPrefs.getString(KEY_LAST_HARNESS, null)?.takeIf { it.isNotBlank() }
        val savedMode = uiPrefs.getString(KEY_LAST_BOARD_MODE, null)
            ?.let { raw -> HomeBoardMode.entries.firstOrNull { it.name == raw } }
            ?: HomeBoardMode.MAIN
        val savedScope = uiPrefs.getString(KEY_LAST_BOARD_SCOPE, null)
            ?.let { raw -> HomeBoardScope.entries.firstOrNull { it.name == raw } }
            ?: HomeBoardScope.ALL
        val savedAttnAllWs = uiPrefs.getBoolean(KEY_LAST_ATTN_ALL_WS, false)
        val savedAnchor = restorePersistedHomeScrollAnchor()
        val selectedHost = hostStore.selectedHostId.value.orEmpty()
        val hasPendingDeepAnchor = selectedHost.isNotEmpty() &&
            savedAnchor.hostId == selectedHost &&
            savedAnchor.workspaceId == savedWs &&
            savedAnchor.harness == savedHarness &&
            savedAnchor.boardMode == savedMode &&
            savedAnchor.boardScope == savedScope &&
            savedAnchor.attentionAllWorkspaces == savedAttnAllWs &&
            (savedAnchor.anchorThreadId != null || savedAnchor.firstVisibleIndex > 0)
        return HomeUiState(
            selectedWorkspaceId = savedWs,
            selectedHarness = savedHarness,
            boardMode = savedMode,
            boardScope = savedScope,
            attentionAllWorkspaces = savedAttnAllWs,
            isRestoringAnchor = hasPendingDeepAnchor,
        )
    }

    private fun computeInitialColdStartHomeAnchor(saved: HomeScrollAnchor): HomeScrollAnchor? {
        val selectedHost = hostStore.selectedHostId.value.orEmpty()
        val st = _homeState.value
        if (selectedHost.isEmpty() || saved.hostId != selectedHost) return null
        val matchesScope = saved.workspaceId == st.selectedWorkspaceId &&
            saved.harness == st.selectedHarness &&
            saved.boardMode == st.boardMode &&
            saved.boardScope == st.boardScope &&
            saved.attentionAllWorkspaces == st.attentionAllWorkspaces
        if (!matchesScope) return null
        return if (saved.anchorThreadId != null || saved.firstVisibleIndex > 0) saved else null
    }

    private fun persistHomeFilterPrefs() {
        val st = _homeState.value
        val editor = uiPrefs.edit()
            .putString(KEY_LAST_BOARD_MODE, st.boardMode.name)
            .putString(KEY_LAST_BOARD_SCOPE, st.boardScope.name)
            .putBoolean(KEY_LAST_ATTN_ALL_WS, st.attentionAllWorkspaces)
        if (st.selectedWorkspaceId.isNullOrBlank()) editor.remove(KEY_LAST_WORKSPACE_ID)
        else editor.putString(KEY_LAST_WORKSPACE_ID, st.selectedWorkspaceId)
        if (st.selectedHarness.isNullOrBlank()) editor.remove(KEY_LAST_HARNESS)
        else editor.putString(KEY_LAST_HARNESS, st.selectedHarness)
        editor.apply()
    }

    private fun restorePersistedHomeScrollAnchor(): HomeScrollAnchor {
        val raw = uiPrefs.getString(KEY_HOME_SCROLL_ANCHOR_JSON, null)
        if (!raw.isNullOrBlank()) {
            val parsed = runCatching {
                val obj = JSONObject(raw)
                val mode = HomeBoardMode.entries.firstOrNull { it.name == obj.optString("m") } ?: HomeBoardMode.MAIN
                val scope = HomeBoardScope.entries.firstOrNull { it.name == obj.optString("sc") } ?: HomeBoardScope.ALL
                HomeScrollAnchor(
                    hostId = obj.optString("h"),
                    workspaceId = obj.optString("w").takeIf { it.isNotBlank() },
                    harness = obj.optString("ha").takeIf { it.isNotBlank() },
                    boardMode = mode,
                    boardScope = scope,
                    attentionAllWorkspaces = obj.optBoolean("aa", false),
                    anchorThreadId = obj.optString("t").takeIf { it.isNotBlank() },
                    firstVisibleIndex = obj.optInt("i", 0).coerceAtLeast(0),
                    firstVisibleOffset = obj.optInt("o", 0).coerceAtLeast(0),
                    loadedPages = obj.optInt("p", 1).coerceAtLeast(1),
                )
            }.getOrNull()
            if (parsed != null) return parsed
        }
        val idx = uiPrefs.getInt(KEY_HOME_SCROLL_INDEX, 0).coerceAtLeast(0)
        val off = uiPrefs.getInt(KEY_HOME_SCROLL_OFFSET, 0).coerceAtLeast(0)
        return HomeScrollAnchor(
            hostId = hostStore.selectedHostId.value.orEmpty(),
            firstVisibleIndex = idx,
            firstVisibleOffset = off,
            loadedPages = 1,
        )
    }

    private fun serializeHomeScrollAnchor(anchor: HomeScrollAnchor): String {
        val obj = JSONObject()
            .put("h", anchor.hostId)
            .put("m", anchor.boardMode.name)
            .put("sc", anchor.boardScope.name)
            .put("aa", anchor.attentionAllWorkspaces)
            .put("i", anchor.firstVisibleIndex)
            .put("o", anchor.firstVisibleOffset)
            .put("p", anchor.loadedPages)
        if (!anchor.workspaceId.isNullOrBlank()) obj.put("w", anchor.workspaceId)
        if (!anchor.harness.isNullOrBlank()) obj.put("ha", anchor.harness)
        if (!anchor.anchorThreadId.isNullOrBlank()) obj.put("t", anchor.anchorThreadId)
        return obj.toString()
    }

    private fun persistHomeScrollAnchorNow(anchor: HomeScrollAnchor) {
        uiPrefs.edit()
            .putString(KEY_HOME_SCROLL_ANCHOR_JSON, serializeHomeScrollAnchor(anchor))
            .putInt(KEY_HOME_SCROLL_INDEX, anchor.firstVisibleIndex)
            .putInt(KEY_HOME_SCROLL_OFFSET, anchor.firstVisibleOffset)
            .apply()
    }

    private fun persistScrollAnchorsNow() {
        val snapshot = synchronized(scrollAnchorsByThread) { scrollAnchorsByThread.entries.map { it.key to it.value } }
        val arr = JSONArray()
        for ((key, anchor) in snapshot) {
            val obj = JSONObject()
                .put("h", key.hostId)
                .put("t", key.threadId)
                .put("i", anchor.firstVisibleIndex)
                .put("o", anchor.firstVisibleOffset)
            if (anchor.anchorItemSeq != null) {
                obj.put("s", anchor.anchorItemSeq)
            }
            arr.put(obj)
        }
        uiPrefs.edit().putString(KEY_SCROLL_ANCHORS_JSON, arr.toString()).apply()
    }

    private fun scheduleDebouncedScrollAnchorsPersist() {
        scrollAnchorPersistJob?.cancel()
        scrollAnchorPersistJob = viewModelScope.launch(Dispatchers.IO) {
            delay(400L)
            persistScrollAnchorsNow()
        }
    }

    fun flushPersistedScrollAnchors() {
        scrollAnchorPersistJob?.cancel()
        scrollAnchorPersistJob = null
        homeAnchorPersistJob?.cancel()
        homeAnchorPersistJob = null
        val anchor = homeScrollAnchor
        cleanupScope.launch {
            persistScrollAnchorsNow()
            persistHomeScrollAnchorNow(anchor)
        }
    }

    private fun restorePersistedScrollAnchors(): Map<ThreadKey, ThreadScrollAnchor> {
        val raw = uiPrefs.getString(KEY_SCROLL_ANCHORS_JSON, null) ?: return emptyMap()
        return runCatching {
            val arr = JSONArray(raw)
            val map = LinkedHashMap<ThreadKey, ThreadScrollAnchor>()
            for (i in 0 until arr.length()) {
                val obj = arr.optJSONObject(i) ?: continue
                val h = obj.optString("h")
                val t = obj.optString("t")
                if (h.isBlank() || t.isBlank()) continue
                val seq = if (obj.has("s") && !obj.isNull("s")) obj.optLong("s") else null
                val idx = obj.optInt("i", 0).coerceAtLeast(0)
                val off = obj.optInt("o", 0).coerceAtLeast(0)
                map[ThreadKey(h, t)] = ThreadScrollAnchor(
                    anchorItemSeq = seq,
                    firstVisibleIndex = idx,
                    firstVisibleOffset = off,
                )
            }
            map
        }.getOrDefault(emptyMap())
    }

    private fun persistScrollAnchors() {
        scheduleDebouncedScrollAnchorsPersist()
    }

    private fun persistActiveDetailRoute(hostId: String?, threadId: String?, wsId: String?) {
        val editor = uiPrefs.edit()
        if (hostId.isNullOrBlank() || threadId.isNullOrBlank()) {
            editor.remove(KEY_LAST_DETAIL_HOST)
                .remove(KEY_LAST_DETAIL_THREAD)
                .remove(KEY_LAST_DETAIL_WS)
        } else {
            editor.putString(KEY_LAST_DETAIL_HOST, hostId)
                .putString(KEY_LAST_DETAIL_THREAD, threadId)
            if (wsId.isNullOrBlank()) editor.remove(KEY_LAST_DETAIL_WS)
            else editor.putString(KEY_LAST_DETAIL_WS, wsId)
        }
        editor.apply()
    }

    private fun migrateInitialPins(): Set<String> {
        val raw = uiPrefs.getStringSet("pinned_threads", emptySet()).orEmpty().toSet()
        if (raw.isEmpty()) return emptySet()
        val paired = hostStore.currentHosts()
        if (paired.size == 1 && raw.any { ':' !in it }) {
            val soleHostId = paired.first().hostId
            val migrated = raw.map { entry ->
                if (':' in entry) entry else "$soleHostId:$entry"
            }.toSet()
            uiPrefs.edit().putStringSet("pinned_threads", migrated).apply()
            return migrated
        }
        return raw
    }

    fun setThemePreference(pref: P4dThemePreference) {
        _themePreference.value = pref
        uiPrefs.edit().putString(KEY_THEME_PREF, pref.wire).apply()
        showToast("已切换主题：${pref.label}", P4dToastKind.Information)
    }

    fun selectHomeTab(tab: P4dHomeTab) {
        _activeHomeTab.value = tab
        uiPrefs.edit().putString(KEY_ACTIVE_HOME_TAB, tab.name).apply()
    }

    fun isThreadPinned(hostId: String, threadId: String): Boolean =
        "$hostId:$threadId" in _pinnedThreadIds.value

    fun togglePinThread(hostId: String, threadId: String) {
        val scopedKey = "$hostId:$threadId"
        val current = _pinnedThreadIds.value
        val alreadyPinned = scopedKey in current
        val next = if (alreadyPinned) current - scopedKey else current + scopedKey
        _pinnedThreadIds.value = next
        uiPrefs.edit().putStringSet("pinned_threads", next).apply()
        showToast(if (!alreadyPinned) "已置顶" else "已取消置顶", P4dToastKind.Success)
    }

    fun isThreadArchived(hostId: String, threadId: String): Boolean =
        "$hostId:$threadId" in _archivedThreadIds.value

    fun archiveThread(hostId: String, threadId: String) {
        val scopedKey = "$hostId:$threadId"
        val next = _archivedThreadIds.value + scopedKey
        _archivedThreadIds.value = next
        uiPrefs.edit().putStringSet(KEY_ARCHIVED_THREADS, next).apply()
        showToast("已归档", P4dToastKind.Information)
    }

    fun unarchiveThread(hostId: String, threadId: String) {
        val scopedKey = "$hostId:$threadId"
        val next = _archivedThreadIds.value - scopedKey
        _archivedThreadIds.value = next
        uiPrefs.edit().putStringSet(KEY_ARCHIVED_THREADS, next).apply()
    }

    fun toggleThreadReadState(hostId: String, threadId: String, currentlyUnread: Boolean) {
        val scopedKey = "$hostId:$threadId"
        if (currentlyUnread) {
            val nextUnread = _manualUnreadThreadIds.value - scopedKey
            val nextRead = _manualReadThreadIds.value + scopedKey
            _manualUnreadThreadIds.value = nextUnread
            _manualReadThreadIds.value = nextRead
            uiPrefs.edit()
                .putStringSet(KEY_MANUAL_UNREAD_THREADS, nextUnread)
                .putStringSet(KEY_MANUAL_READ_THREADS, nextRead)
                .apply()
            showToast("已标为已读", P4dToastKind.Information)
        } else {
            val nextUnread = _manualUnreadThreadIds.value + scopedKey
            val nextRead = _manualReadThreadIds.value - scopedKey
            _manualUnreadThreadIds.value = nextUnread
            _manualReadThreadIds.value = nextRead
            uiPrefs.edit()
                .putStringSet(KEY_MANUAL_UNREAD_THREADS, nextUnread)
                .putStringSet(KEY_MANUAL_READ_THREADS, nextRead)
                .apply()
            showToast("已标为未读", P4dToastKind.Information)
        }
    }

    fun markThreadReadOnOpen(hostId: String, threadId: String) {
        val scopedKey = "$hostId:$threadId"
        if (scopedKey in _manualUnreadThreadIds.value) {
            val nextUnread = _manualUnreadThreadIds.value - scopedKey
            _manualUnreadThreadIds.value = nextUnread
            uiPrefs.edit().putStringSet(KEY_MANUAL_UNREAD_THREADS, nextUnread).apply()
        }
    }

    fun loadInlineSubSessions(hostId: String, parentThreadId: String, sharedWorkspaceId: String?) {
        val key = "$hostId:$parentThreadId"
        val existing = _inlineSubSessions.value[key]
        if (existing != null && (existing.isLoading || existing.rows.isNotEmpty())) return
        _inlineSubSessions.update { it + (key to SubSessionChildrenPage(isLoading = true)) }
        viewModelScope.launch {
            runCatching {
                PeerClient.listThreadIndex(
                    hostId = hostId,
                    view = ThreadIndexView.CHILDREN,
                    sharedWorkspaceId = sharedWorkspaceId,
                    parentThreadId = parentThreadId,
                    limit = 20,
                )
            }.onSuccess { res ->
                _inlineSubSessions.update {
                    it + (
                        key to SubSessionChildrenPage(
                            rows = res.rows,
                            nextCursor = res.nextCursor,
                            hasMore = res.hasMore,
                            isLoading = false,
                        )
                    )
                }
            }.onFailure { err ->
                _inlineSubSessions.update {
                    it + (key to SubSessionChildrenPage(isLoading = false, errorMessage = err.message ?: "加载子会话失败"))
                }
            }
        }
    }

    fun openSubSessionsSheetForRow(row: RemoteThreadIndexRow) {
        val summary = row.summary
        cancelSubSessionsJobs()
        val sheetGen = subSessionsGen.incrementAndGet()
        val protoCaps = getHostProtocolCapabilities(summary.hostId)
        val isLegacy = protoCaps != null && !protoCaps.supportsThreadIndex

        _subSessionsState.value = SubSessionsState(
            isOpen = true,
            rootHostId = summary.hostId,
            rootThreadId = summary.threadId,
            rootTitle = summary.title,
            rootWorkspaceId = summary.sharedWorkspaceId,
            rootPathComplete = true,
            filterMode = SubSessionFilterMode.ALL,
            expandedParents = setOf(summary.threadId),
            isLegacyIncomplete = isLegacy,
            automationAnchorSink = automationAnchorSink,
        )
        if (isLegacy) {
            scanLegacySubTreeSingleFlight(expectedSheetGen = sheetGen, targetPages = 1, appendNextPage = false)
        } else {
            loadChildrenForParent(parentThreadId = summary.threadId, cursor = null, expectedSheetGen = sheetGen)
        }
    }

    fun openLatestReadableThread(): Boolean {
        val active = _threadState.value
        if (active.hostId.isNotBlank() && active.threadId.isNotBlank()) {
            openThread(active.hostId, active.threadId, active.sharedWorkspaceId, active.summary?.title)
            return true
        }
        val firstRow = _homeState.value.mainRows.firstOrNull { !isThreadArchived(it.summary.hostId, it.summary.threadId) }
            ?: _homeState.value.indexRows.firstOrNull { !isThreadArchived(it.summary.hostId, it.summary.threadId) }
        if (firstRow != null) {
            val s = firstRow.summary
            openThread(s.hostId, s.threadId, s.sharedWorkspaceId, s.title)
            return true
        }
        val savedHost = uiPrefs.getString(KEY_LAST_DETAIL_HOST, null)
        val savedThread = uiPrefs.getString(KEY_LAST_DETAIL_THREAD, null)
        val savedWs = uiPrefs.getString(KEY_LAST_DETAIL_WS, null)
        if (!savedHost.isNullOrBlank() && !savedThread.isNullOrBlank() && hostStore.findHost(savedHost) != null) {
            openThread(savedHost, savedThread, savedWs, null)
            return true
        }
        showToast("暂无可阅读的会话", P4dToastKind.Information)
        return false
    }

    fun updateDraft(hostId: String, threadId: String, text: String) {
        val key = ThreadKey(hostId, threadId)
        draftVersionByThread[key] = (draftVersionByThread[key] ?: 0L) + 1L
        _draftsByThread.update { map ->
            if (text.isEmpty()) map - key else map + (key to text)
        }
    }

    fun saveScrollAnchor(
        hostId: String,
        threadId: String,
        anchorItemSeq: Long?,
        firstVisibleIndex: Int,
        firstVisibleOffset: Int,
    ) {
        // P2-R4-01: Never overwrite an existing valid `itemSeq` anchor with `null` (e.g. during empty load)!
        if (anchorItemSeq == null) return
        val key = ThreadKey(hostId, threadId)
        synchronized(scrollAnchorsByThread) {
            scrollAnchorsByThread.remove(key)
            scrollAnchorsByThread[key] = ThreadScrollAnchor(
                anchorItemSeq = anchorItemSeq,
                firstVisibleIndex = firstVisibleIndex,
                firstVisibleOffset = firstVisibleOffset,
            )
            while (scrollAnchorsByThread.size > MAX_PERSISTED_SCROLL_ANCHORS) {
                val oldest = scrollAnchorsByThread.entries.firstOrNull()?.key ?: break
                scrollAnchorsByThread.remove(oldest)
            }
        }
        persistScrollAnchors()
    }

    fun getScrollAnchor(hostId: String, threadId: String): ThreadScrollAnchor? =
        synchronized(scrollAnchorsByThread) { scrollAnchorsByThread[ThreadKey(hostId, threadId)] }

    fun clearPendingLocateTarget() {
        _threadState.update { it.copy(pendingLocateTargetSeq = null) }
    }

    fun clearAnchorTarget() {
        _threadState.update { it.copy(anchorTargetSeq = null, anchorTargetOffset = 0) }
    }

    fun continueRestoringScrollAnchor() {
        val detail = _threadState.value
        val saved = getScrollAnchor(detail.hostId, detail.threadId) ?: return
        if (saved.anchorItemSeq == null || !detail.anchorRestoreExhausted || detail.isRestoringAnchor) return
        val gen = openGenerationCounter.get()
        anchorRestoreJob?.cancel()
        _threadState.update { it.copy(isRestoringAnchor = true, anchorRestoreExhausted = false) }
        anchorRestoreJob = viewModelScope.launch {
            restoreSavedScrollAnchorBySeq(gen, saved)
        }
    }

    fun clearHomeAnchorTarget() {
        _homeState.update {
            it.copy(
                isRestoringAnchor = false,
                pendingAnchorThreadId = null,
                pendingAnchorIndex = null,
                pendingAnchorOffset = 0,
                pendingAnchorIsBackgroundAdjust = false,
            )
        }
    }

    /**
     * P2-R10-03 / P2-R11-02: Signals that the user actively scrolled Home (including while a
     * background refresh is in flight) AND immediately revokes any unconsumed ordinary background
     * scroll-compensation target (never revoking genuine cold-start restore!).
     */
    fun notifyHomeUserScrolled() {
        homeUserScrollGen.incrementAndGet()
        val st = _homeState.value
        if (st.pendingAnchorIsBackgroundAdjust &&
            (st.pendingAnchorThreadId != null || st.pendingAnchorIndex != null)
        ) {
            _homeState.update { cur ->
                if (cur.pendingAnchorIsBackgroundAdjust) {
                    cur.copy(
                        pendingAnchorThreadId = null,
                        pendingAnchorIndex = null,
                        pendingAnchorOffset = 0,
                        pendingAnchorIsBackgroundAdjust = false,
                    )
                } else cur
            }
        }
    }

    fun saveHomeScrollAnchor(
        anchorThreadId: String?,
        firstVisibleIndex: Int,
        firstVisibleOffset: Int,
    ) {
        // P2-R4-01 / P2-R5-01: Pause writeback during cold-start deep-page anchor restore or empty load,
        // and persist stable `(hostId, queryScope, anchorThreadId, index, offset, loadedPages)`!
        val hostId = selectedHostId.value ?: return
        val st = _homeState.value
        if (st.isRestoringAnchor || st.pendingAnchorThreadId != null || st.pendingAnchorIndex != null) {
            return
        }
        val activeRows = when (st.boardScope) {
            HomeBoardScope.ATTENTION -> st.attentionRows
            else -> st.indexRows
        }
        val activeEmpty = activeRows.isEmpty()
        if (activeEmpty &&
            firstVisibleIndex == 0 &&
            firstVisibleOffset == 0 &&
            (homeScrollAnchor.anchorThreadId != null ||
                homeScrollAnchor.firstVisibleIndex > 0 ||
                homeScrollAnchor.firstVisibleOffset > 0)
        ) {
            return
        }
        // P2-R8-02: Do NOT clear or overwrite a paused `pendingColdStartHomeAnchor` while the user
        // is merely scrolling down to tap "加载更多" to continue deep-page recovery!
        if (pendingColdStartHomeAnchor != null) {
            return
        }
        val pagesLoaded = if (st.boardScope == HomeBoardScope.ATTENTION) {
            attentionLoadedPages.coerceAtLeast(1)
        } else {
            homeLoadedPages.coerceAtLeast(1)
        }
        val cleanAnchorId = anchorThreadId?.takeIf { it.isNotBlank() }
        // P2-R12-02: Capture the primary visible row's exact `updatedAtMs` keyset timestamp so
        // activity-ordered boards (`updated_at_ms DESC, id ASC`) use an exact monotonic sort
        // boundary instead of fragile neighbor heuristics (immune to neighbor reorderings!).
        val anchorUpdatedAtMs = cleanAnchorId?.let { tid ->
            activeRows.firstOrNull { it.summary.threadId == tid }?.summary?.updatedAtMs?.takeIf { it > 0L }
        }
        val clampedIdx = firstVisibleIndex.coerceAtLeast(0)
        val clampedOff = firstVisibleOffset.coerceAtLeast(0)
        if (cleanAnchorId != homeScrollAnchor.anchorThreadId ||
            clampedIdx != homeScrollAnchor.firstVisibleIndex ||
            clampedOff != homeScrollAnchor.firstVisibleOffset
        ) {
            homeUserScrollGen.incrementAndGet()
        }
        val next = HomeScrollAnchor(
            hostId = hostId,
            workspaceId = st.selectedWorkspaceId,
            harness = st.selectedHarness,
            boardMode = st.boardMode,
            boardScope = st.boardScope,
            attentionAllWorkspaces = st.attentionAllWorkspaces,
            anchorThreadId = cleanAnchorId,
            anchorUpdatedAtMs = anchorUpdatedAtMs,
            firstVisibleIndex = clampedIdx,
            firstVisibleOffset = clampedOff,
            loadedPages = pagesLoaded,
        )
        homeScrollAnchor = next
        homeAnchorPersistJob?.cancel()
        homeAnchorPersistJob = viewModelScope.launch(Dispatchers.IO) {
            delay(400L)
            persistHomeScrollAnchorNow(next)
        }
    }

    fun getHomeScrollAnchor(): HomeScrollAnchor = homeScrollAnchor

    // -----------------------------------------------------------------------
    // Foreground Resume Calibration (`P1-R1-09` / `P2-R4-02`)
    // -----------------------------------------------------------------------

    fun onAppForegrounded() {
        refreshAppUpdateInstallPermission()
        if (hostStore.currentHosts().isEmpty()) return
        P4dRelayForegroundService.startOrSync(app)
        when (val current = _route.value) {
            is P4dRoute.Home -> {
                if (selectedHostId.value != null) {
                    // P2-R4-02: Preserve loaded multi-page Home/Attention scope on foreground resume!
                    refreshHome(preserveLoadedPages = true)
                }
            }
            is P4dRoute.ThreadDetail -> {
                val detail = _threadState.value
                if (detail.hostId == current.hostId &&
                    detail.threadId == current.threadId &&
                    !detail.isLoading &&
                    activeThreadSubscribeJob?.isActive != true
                ) {
                    val afterSeq = transcriptBySeq.lastRealSeqOrNull()?.minus(1L)?.coerceAtLeast(0L)
                    resubscribeActiveThread(
                        hostId = detail.hostId,
                        threadId = detail.threadId,
                        sharedWorkspaceId = detail.sharedWorkspaceId ?: current.sharedWorkspaceId,
                        afterSeq = afterSeq,
                    )
                    // P1-R3-06: Re-validate ancestry path & host-wide rollup on foreground resume
                    val openGen = openGenerationCounter.get()
                    if (getHostProtocolCapabilities(detail.hostId)?.supportsThreadIndex == true) {
                        scheduleThreadPathReload(detail.hostId, detail.threadId, openGen)
                    }
                    if (_subSessionsState.value.isOpen && _subSessionsState.value.rootHostId == detail.hostId) {
                        refreshOpenSubSessions()
                    }
                }
            }
            is P4dRoute.Pairing -> Unit
        }
    }

    // -----------------------------------------------------------------------
    // Service Push Event Loop & Epoch-Safe Subscriptions (`P1-R2-01`, `P1-R2-02`)
    // -----------------------------------------------------------------------

    private fun observeServiceEvents() {
        viewModelScope.launch {
            P4dRelayForegroundService.events.collect { event ->
                when (event) {
                    is MobileBridgeEvent.HostStateChanged -> handleHostStateChanged(event)
                    is MobileBridgeEvent.ThreadStreamEvent -> handleThreadStreamEvent(event)
                    is MobileBridgeEvent.ThreadIndexInvalidated -> handleThreadIndexInvalidated(event)
                    is MobileBridgeEvent.ThreadIndexClosed -> handleThreadIndexClosed(event)
                    is MobileBridgeEvent.Notification -> {
                        if (_route.value is P4dRoute.Home && event.payload.hostId == selectedHostId.value) {
                            scheduleCoalescedIndexRefresh(event.payload.hostId)
                        }
                    }
                }
            }
        }
    }

    private fun observeDroppedEvents() {
        viewModelScope.launch {
            var lastSeen = P4dRelayForegroundService.droppedEventCount.value
            P4dRelayForegroundService.droppedEventCount.collect { count ->
                if (count > lastSeen) {
                    lastSeen = count
                    when (val current = _route.value) {
                        is P4dRoute.ThreadDetail -> {
                            val detail = _threadState.value
                            if (detail.hostId == current.hostId && detail.threadId == current.threadId) {
                                val afterSeq = transcriptBySeq.lastRealSeqOrNull()?.minus(1L)?.coerceAtLeast(0L)
                                resubscribeActiveThread(
                                    hostId = detail.hostId,
                                    threadId = detail.threadId,
                                    sharedWorkspaceId = detail.sharedWorkspaceId,
                                    afterSeq = afterSeq,
                                )
                            }
                        }
                        is P4dRoute.Home -> {
                            selectedHostId.value?.let { scheduleCoalescedIndexRefresh(it) }
                        }
                        is P4dRoute.Pairing -> Unit
                    }
                }
            }
        }
    }

    private fun handleHostStateChanged(event: MobileBridgeEvent.HostStateChanged) {
        if (!event.connected) {
            // P1-R6-02 / P1-R7-01: Per-host disconnect invalidation (clears connected epoch & bumps
            // only this host's capGen; never bumps global `indexSubGen`!).
            lastConnectedHostEpoch.remove(event.hostId)
            if (activeIndexSub?.hostId == event.hostId) {
                activeIndexSub = null
            }
            clearHostCapabilities(event.hostId)
            if (selectedHostId.value == event.hostId) {
                coldAnchorContinuationJob?.cancel()
                coldAnchorContinuationJob = null
                homeRefreshJob?.cancel()
                homeLoadMoreJob?.cancel()
                attentionRefreshJob?.cancel()
                attentionLoadMoreJob?.cancel()
                homeRefreshCounter.incrementAndGet()
                attentionRefreshCounter.incrementAndGet()
                attentionLoadMoreReqGen.incrementAndGet()
                _homeState.update {
                    it.copy(
                        capabilities = null,
                        capabilitiesError = null,
                        isRefreshing = false,
                        isLoadingMore = false,
                        attentionIsLoading = false,
                        attentionIsLoadingMore = false,
                        isRestoringAnchor = false,
                    )
                }
            }
            // P1-R7-02 / P2-R6-01 / P2-R7-01: Invalidate old subscription (`subscriptionId = null`,
            // `connectionEpoch = 0L`) on disconnect AND cleanly finish BOTH normal initial load AND
            // post-deep-link handoff initialization so temporary flags never stick!
            val activeDetail = _threadState.value
            if (_route.value is P4dRoute.ThreadDetail && activeDetail.hostId == event.hostId) {
                val initInProgress = activeDetail.isLoading ||
                    detailInitialInitPending ||
                    activeDetail.isLoadingPath ||
                    activeDetail.isRestoringAnchor ||
                    activeDetail.isLocatingPending
                activeThreadSubscribeJob?.cancel()
                activeThreadSubscribeJob = null
                threadSubscribeReqGen.incrementAndGet()
                if (activeDetail.isLoading || detailInitialInitPending) {
                    detailInitialInitPending = true
                }
                _threadState.update { st ->
                    if (st.hostId == event.hostId && st.threadId == activeDetail.threadId) {
                        st.copy(
                            subscriptionId = null,
                            connectionEpoch = 0L,
                            isLoading = false,
                            isLoadingPath = if (initInProgress) false else st.isLoadingPath,
                            isRestoringAnchor = if (initInProgress) false else st.isRestoringAnchor,
                            isLocatingPending = if (initInProgress) false else st.isLocatingPending,
                            capabilities = null,
                            capabilitiesError = "主机连接已断开，受限操作已临时锁定",
                            errorMessage = if (st.items.isEmpty()) "主机连接已断开，重连后将自动恢复" else st.errorMessage,
                        )
                    } else st
                }
            }
            // P1-R2-01: On disconnect, bump fileViewerGen, cancel jobs, AND invalidate open unpublished viewer state!
            val viewer = _fileViewerState.value
            if (viewer.isOpen && viewer.hostId == event.hostId) {
                fileViewerGen.incrementAndGet()
                cancelAllFileJobsAndClearSaf()
                viewer.cachedFile?.let { RemoteFileTransfer.releasePreviewRef(app, it) }
                _fileViewerState.update { st ->
                    if (st.hostId == event.hostId) {
                        st.copy(
                            isLoading = false,
                            isSavingDownload = false,
                            isSharing = false,
                            cachedFile = null,
                            legacyPreview = null,
                            savedResult = null,
                            error = RemoteFileException(
                                RemoteFileErrorKind.GENERIC,
                                "host_disconnected",
                                "主机连接已断开，已中断访问并释放未公开缓存，重连后可重试。",
                            ),
                        )
                    } else st
                }
                showToast("主机连接已断开，文件预览已中止", P4dToastKind.Warning)
            }
            return
        }

        // P1-R7-01: Ignore duplicate same-epoch `connected=true` confirmations when no disconnect or
        // revocation occurred in between, so in-flight same-epoch deep links / setup are never killed!
        val prevConnectedEpoch = lastConnectedHostEpoch[event.hostId]
        if (prevConnectedEpoch != null && event.connectionEpoch > 0L && prevConnectedEpoch == event.connectionEpoch) {
            return
        }
        if (event.connectionEpoch > 0L) {
            lastConnectedHostEpoch[event.hostId] = event.connectionEpoch
        }

        // Reconnected: re-authenticate & re-establish valid thread + index subscriptions
        clearHostCapabilities(event.hostId)
        val currentRoute = _route.value
        if (currentRoute is P4dRoute.ThreadDetail && currentRoute.hostId == event.hostId) {
            val detail = _threadState.value
            val alreadyLiveOnThisEpoch = detail.subscriptionId != null &&
                event.connectionEpoch > 0L &&
                detail.connectionEpoch == event.connectionEpoch
            // P1-R7-01 / P1-R8-01 / P1-R9-02: If the active detail ALREADY holds a live-verified
            // subscription on this exact epoch (e.g. cold-start deep link or foreground subscribe beat
            // the async event), keep that valid subscription and run owned capability + index/path
            // calibration; otherwise let `resubscribeActiveThread` own BOTH resubscription AND
            // capability calibration (avoiding duplicate competing capability queries!).
            if (!alreadyLiveOnThisEpoch) {
                val afterSeq = if (detailInitialInitPending) null
                else transcriptBySeq.lastRealSeqOrNull()?.minus(1L)?.coerceAtLeast(0L)
                resubscribeActiveThread(
                    hostId = currentRoute.hostId,
                    threadId = currentRoute.threadId,
                    sharedWorkspaceId = detail.sharedWorkspaceId ?: currentRoute.sharedWorkspaceId,
                    afterSeq = afterSeq,
                )
            } else {
                val openGen = openGenerationCounter.get()
                detailCapabilitiesJob?.cancel()
                detailCapabilitiesJob = viewModelScope.launch {
                    val wsId = detail.sharedWorkspaceId ?: currentRoute.sharedWorkspaceId
                    // P1-R9-02 / P1-R10-02: Monotonic capability ownership + post-suspend openGen/route check!
                    val outcome = fetchDetailCapabilitiesOwned(
                        hostId = event.hostId,
                        threadId = currentRoute.threadId,
                        sharedWorkspaceId = wsId,
                        expectedOpenGen = openGen,
                    )
                    if (outcome.superseded || openGenerationCounter.get() != openGen) return@launch
                    val caps = outcome.caps
                    if (caps != null) {
                        ensureThreadIndexSubscription(event.hostId, caps)
                        // P1-R10-02: Re-verify openGen, active route & detail identity AFTER
                        // `ensureThreadIndexSubscription` resumes so a stale calibration job NEVER
                        // cancels a newly opened thread's ancestry path query!
                        val curRouteNow = _route.value
                        val curDetailNow = _threadState.value
                        if (openGenerationCounter.get() != openGen ||
                            curRouteNow !is P4dRoute.ThreadDetail ||
                            curRouteNow.hostId != event.hostId ||
                            curRouteNow.threadId != currentRoute.threadId ||
                            curDetailNow.hostId != event.hostId ||
                            curDetailNow.threadId != currentRoute.threadId
                        ) {
                            return@launch
                        }
                        if (caps.supportsThreadIndex) {
                            scheduleThreadPathReload(currentRoute.hostId, currentRoute.threadId, openGen)
                        } else {
                            _threadState.update { st ->
                                if (openGenerationCounter.get() == openGen &&
                                    st.hostId == event.hostId &&
                                    st.threadId == currentRoute.threadId
                                ) {
                                    st.copy(isLoadingPath = false)
                                } else st
                            }
                        }
                        if (caps.supportsContextProposals) {
                            refreshPendingContextProposals(
                                hostId = currentRoute.hostId,
                                threadId = currentRoute.threadId,
                                sharedWorkspaceId = wsId,
                                expectedOpenGen = openGen,
                                capabilities = caps,
                            )
                        }
                        if (caps.supportsPinnedOutputs) {
                            refreshPinnedOutputs(
                                hostId = currentRoute.hostId,
                                threadId = currentRoute.threadId,
                                sharedWorkspaceId = wsId,
                                expectedOpenGen = openGen,
                                capabilities = caps,
                            )
                        } else {
                            _threadState.update { st ->
                                if (openGenerationCounter.get() == openGen &&
                                    st.hostId == event.hostId &&
                                    st.threadId == currentRoute.threadId &&
                                    st.pinnedOutputs.isNotEmpty()
                                ) {
                                    st.copy(pinnedOutputs = emptyList())
                                } else st
                            }
                        }
                    } else {
                        _threadState.update { st ->
                            if (openGenerationCounter.get() == openGen &&
                                st.hostId == event.hostId &&
                                st.threadId == currentRoute.threadId
                            ) {
                                st.copy(isLoadingPath = false, pinnedOutputs = emptyList())
                            } else st
                        }
                    }
                }
            }
        } else if (currentRoute is P4dRoute.Home && selectedHostId.value == event.hostId) {
            refreshHome(preserveLoadedPages = true)
        }
    }

    private fun handleThreadIndexInvalidated(event: MobileBridgeEvent.ThreadIndexInvalidated) {
        val activeSub = activeIndexSub ?: return
        if (activeSub.hostId != event.hostId) return
        if (event.subscriptionId != 0L && activeSub.subscriptionId != event.subscriptionId) return
        if (event.connectionEpoch > 0L && activeSub.connectionEpoch > 0L && event.connectionEpoch != activeSub.connectionEpoch) {
            return
        }
        scheduleCoalescedIndexRefresh(event.hostId)
    }

    private fun handleThreadIndexClosed(event: MobileBridgeEvent.ThreadIndexClosed) {
        val current = activeIndexSub
        val matchesCurrentSub = current != null &&
            current.hostId == event.hostId &&
            (event.subscriptionId == 0L || current.subscriptionId == event.subscriptionId) &&
            (event.connectionEpoch == 0L || current.connectionEpoch == 0L || current.connectionEpoch == event.connectionEpoch)

        val currentEpoch = currentHostEpoch(event.hostId)
        val isRevocationReason = event.reason in setOf("grant_changed", "grant_expired", "unauthorized")
        val isNotStaleEpoch = currentEpoch == 0L || event.connectionEpoch == 0L || event.connectionEpoch >= currentEpoch

        if (!matchesCurrentSub && !(isRevocationReason && isNotStaleEpoch)) {
            return
        }

        if (matchesCurrentSub) {
            activeIndexSub = null
        }

        if (isRevocationReason) {
            invalidateHostSensitiveStateOnRevocation(event.hostId, event.reason)
            return
        }

        if (selectedHostId.value == event.hostId && _route.value is P4dRoute.Home) {
            refreshHome(preserveLoadedPages = true)
        }
    }

    /**
     * P1-R2-01 / P1-R3-01: Complete sensitive state purge on `grant_changed` / `grant_expired` / `unauthorized`!
     * Immediately advances openGeneration, navigationGen, detailSessionRevision, and hostAuthGeneration
     * BEFORE cancelling all dependent history/locate/path/rollup/subscribe/file tasks so no stale response
     * can write back, clears Compose local tool sheets, and re-verifies authorization from scratch.
     */
    private fun invalidateHostSensitiveStateOnRevocation(hostId: String, reason: String) {
        lastConnectedHostEpoch.remove(hostId)
        cancelAttachmentUploadsForHost(hostId)
        RemoteFileTransfer.clearHostCache(app, hostId)
        com.pocket4d.mobile.ui.ChatImageThumbnailCache.clearHost(hostId)
        clearHostCapabilities(hostId)
        navigationGen.incrementAndGet()
        deepLinkJob?.cancel()
        deepLinkPreBuffer = null

        // 1. Invalidate open file viewer for this host
        val viewer = _fileViewerState.value
        if (viewer.isOpen && viewer.hostId == hostId) {
            fileViewerGen.incrementAndGet()
            cancelAllFileJobsAndClearSaf()
            viewer.cachedFile?.let { RemoteFileTransfer.releasePreviewRef(app, it) }
            _fileViewerState.update { st ->
                if (st.hostId == hostId) {
                    st.copy(
                        isLoading = false,
                        isSavingDownload = false,
                        isSharing = false,
                        cachedFile = null,
                        legacyPreview = null,
                        savedResult = null,
                        error = RemoteFileException(
                            kind = RemoteFileErrorKind.PERMISSION_DENIED_FILE_BYTES,
                            code = reason,
                            message = "桌面端授权已变更或撤销，已立即清除未公开缓存并中止文件访问。请确认桌面端权限后重新打开。",
                            canFallbackToTextPreview = false,
                        ),
                    )
                } else st
            }
        }

        // 2. Close sub-sessions sheet if it displays this host's tree
        if (_subSessionsState.value.isOpen && _subSessionsState.value.rootHostId == hostId) {
            closeSubSessionsSheet()
        }

        // 3. Purge active thread detail via unified helper (`P1-R4-01`: resets isSending & isResolvingInteractionId!)
        val detail = _threadState.value
        if (_route.value is P4dRoute.ThreadDetail && detail.hostId == hostId) {
            val nextOpenGen = purgeActiveThreadDetailForInaccessibleOrRevoked(
                hostId = detail.hostId,
                threadId = detail.threadId,
                sharedWorkspaceId = detail.sharedWorkspaceId,
                keepReloading = true,
                errorMessage = null,
            )

            // Re-verify authorization from server under the fresh openGeneration
            subscribeAndInstallThread(
                hostId = detail.hostId,
                threadId = detail.threadId,
                sharedWorkspaceId = detail.sharedWorkspaceId,
                afterSeq = null,
                openGen = nextOpenGen,
                isInitialOpen = true,
                allowFullFallbackRetry = false,
            )
        }

        // 4. Purge search & home cached data for this host, then refresh cleanly
        if (selectedHostId.value == hostId) {
            workspacesLoadedForHostId = null
            coldAnchorContinuationJob?.cancel()
            coldAnchorContinuationJob = null
            indexRefreshPendingAfterColdAnchor = false
            searchDebounceJob?.cancel()
            searchLoadMoreJob?.cancel()
            searchRefreshCounter.incrementAndGet()
            _searchState.value = SearchUiState()
            _homeState.update {
                it.copy(
                    mainRows = emptyList(),
                    mainHasMore = false,
                    indexRows = emptyList(),
                    attentionRows = emptyList(),
                    attentionThreadCount = 0,
                    attentionCountIsExact = true,
                    attentionIsLoading = false,
                    attentionIsLoadingMore = false,
                    capabilities = null,
                    capabilitiesError = null,
                    nextCursor = null,
                    hasMore = false,
                    attentionNextCursor = null,
                    attentionHasMore = false,
                )
            }
            homeLoadedPages = 1
            attentionLoadedPages = 1
            pendingColdStartHomeAnchor = null
            refreshHome()
        }

        showToast("主机授权已变更，正在重新校验权限与会话可见范围", P4dToastKind.Warning)
    }

    private fun scheduleCoalescedIndexRefresh(hostId: String) {
        indexInvalidationJobs[hostId]?.cancel()
        indexInvalidationJobs[hostId] = viewModelScope.launch {
            delay(250L)
            if (selectedHostId.value == hostId && _route.value is P4dRoute.Home) {
                // P2-R6-02 / P2-R9-03: Coalesce index invalidations while ANY deep-page anchor
                // recovery is active, paused awaiting "加载更多", or manually continuing!
                if (pendingColdStartHomeAnchor != null) {
                    indexRefreshPendingAfterColdAnchor = true
                } else {
                    refreshThreadsOnly(preserveLoadedPages = true)
                }
            }
            val subState = _subSessionsState.value
            if (subState.isOpen && subState.rootHostId == hostId) {
                refreshOpenSubSessions()
            }
            val detail = _threadState.value
            if (_route.value is P4dRoute.ThreadDetail && detail.hostId == hostId) {
                val openGen = openGenerationCounter.get()
                // P1-R3-06: Re-query authoritative ancestry path on index invalidation so newly
                // archived/revoked ancestors are pruned immediately, AND force host-wide root rollup!
                if (getHostProtocolCapabilities(hostId)?.supportsThreadIndex == true) {
                    scheduleThreadPathReload(detail.hostId, detail.threadId, openGen)
                } else {
                    refreshDetailRootRollup(
                        hostId = detail.hostId,
                        rootThreadId = detail.detailStack.firstOrNull()?.threadId ?: detail.threadId,
                        expectedGen = openGen,
                        forceRemote = true,
                    )
                }
            }
        }
    }

    private suspend fun ensureThreadIndexSubscription(hostId: String, caps: RemoteCapabilities?) {
        indexSubMutex.withLock {
            // P1-R4-02: Verify target host is still relevant BEFORE deciding to tear down any active index sub!
            val isStillRelevant = selectedHostId.value == hostId ||
                (_route.value as? P4dRoute.ThreadDetail)?.hostId == hostId
            if (!isStillRelevant) return

            if (caps?.supportsThreadIndexEvents != true) {
                if (activeIndexSub?.hostId == hostId) {
                    unsubscribeIndexLocked()
                }
                return
            }

            val currentStatusEpoch = currentHostEpoch(hostId)
            val existing = activeIndexSub
            if (existing != null &&
                existing.hostId == hostId &&
                (currentStatusEpoch == 0L || existing.connectionEpoch == currentStatusEpoch)
            ) {
                return
            }

            unsubscribeIndexLocked()
            val reqGen = indexSubGen.incrementAndGet()
            val reqCapGen = currentHostCapGen(hostId)
            val reqAuthGen = RemoteFileTransfer.currentHostAuthGeneration(hostId)
            val startedConnected = hostStatuses.value[hostId]?.connected != false
            // P1-R3-03 / P1-R5-02 / P1-R6-01 / P1-R6-02: Atomic JNI handoff + per-host capGen & live epoch guard!
            val createdRef = AtomicReference<SubscribeThreadIndexResult?>(null)
            var installed = false
            try {
                val preStatus = PeerClient.hostConnectionStatus(hostId)
                if (!preStatus.connected) return
                val reqLiveEpoch = preStatus.connectionEpoch
                val sub = PeerClient.subscribeThreadIndex(hostId, createdRef = createdRef)
                val postStatus = PeerClient.hostConnectionStatus(hostId)
                val resolvedHost = sub.hostId.ifBlank { hostId }
                val liveEpochMatches = postStatus.connected &&
                    postStatus.connectionEpoch == reqLiveEpoch &&
                    (sub.connectionEpoch == 0L || postStatus.connectionEpoch == 0L || sub.connectionEpoch == postStatus.connectionEpoch)
                val stillRelevantNow = indexSubGen.get() == reqGen &&
                    liveEpochMatches &&
                    currentHostCapGen(hostId) == reqCapGen &&
                    RemoteFileTransfer.currentHostAuthGeneration(hostId) == reqAuthGen &&
                    !(startedConnected && hostStatuses.value[hostId]?.connected == false) && (
                    selectedHostId.value == resolvedHost ||
                        (_route.value as? P4dRoute.ThreadDetail)?.hostId == resolvedHost
                    )
                if (!stillRelevantNow) {
                    return
                }
                createdRef.set(null)
                installed = true
                activeIndexSub = ActiveIndexSub(
                    hostId = resolvedHost,
                    subscriptionId = sub.subscriptionId,
                    connectionEpoch = sub.connectionEpoch,
                )
            } catch (e: CancellationException) {
                throw e
            } catch (_: Throwable) {
                // Best-effort subscription; UI degrades cleanly to manual/foreground refresh
            } finally {
                if (!installed) {
                    createdRef.getAndSet(null)?.let { orphan ->
                        PeerClient.unsubscribeThreadIndexFireAndForget(
                            hostId = orphan.hostId.ifBlank { hostId },
                            subscriptionId = orphan.subscriptionId,
                            connectionEpoch = orphan.connectionEpoch.takeIf { it > 0L },
                        )
                    }
                }
            }
        }
    }

    private fun unsubscribeIndexIfAny() {
        indexSubGen.incrementAndGet()
        val current = activeIndexSub ?: return
        activeIndexSub = null
        cleanupScope.launch {
            runCatching {
                PeerClient.unsubscribeThreadIndex(
                    hostId = current.hostId,
                    subscriptionId = current.subscriptionId,
                    connectionEpoch = current.connectionEpoch.takeIf { it > 0L },
                )
            }
        }
    }

    private fun unsubscribeIndexLocked() {
        indexSubGen.incrementAndGet()
        val current = activeIndexSub ?: return
        activeIndexSub = null
        cleanupScope.launch {
            runCatching {
                PeerClient.unsubscribeThreadIndex(
                    hostId = current.hostId,
                    subscriptionId = current.subscriptionId,
                    connectionEpoch = current.connectionEpoch.takeIf { it > 0L },
                )
            }
        }
    }

    private fun handleThreadStreamEvent(event: MobileBridgeEvent.ThreadStreamEvent) {
        // P1-R3-05: Capture stream events for an in-flight background deep-link target BEFORE
        // filtering by currently visible thread so live updates arriving during pre-auth are never lost!
        val dlBuf = deepLinkPreBuffer
        if (dlBuf != null && dlBuf.hostId == event.hostId && dlBuf.threadId == event.threadId) {
            if (dlBuf.buffer.events.size >= MAX_PRE_SNAPSHOT_BUFFER) {
                dlBuf.buffer.events.removeFirst()
                dlBuf.buffer.overflowed = true
            }
            dlBuf.buffer.events.addLast(event)
        }

        val active = _threadState.value
        if (active.hostId != event.hostId || active.threadId != event.threadId) return

        // P1-R2-02: Buffer into the CURRENT subscription request's dedicated buffer while snapshot loads
        if (!isSnapshotReady) {
            val buf = pendingSubBuffer?.second ?: return
            if (buf.events.size >= MAX_PRE_SNAPSHOT_BUFFER) {
                buf.events.removeFirst()
                buf.overflowed = true
            }
            buf.events.addLast(event)
            return
        }

        val activeSubId = active.subscriptionId ?: return
        if (event.subscriptionId != 0L && activeSubId != event.subscriptionId) return
        if (active.connectionEpoch > 0L && event.connectionEpoch > 0L && active.connectionEpoch != event.connectionEpoch) {
            return
        }

        applyThreadStreamEvent(event)
    }

    private fun applyThreadStreamEvent(
        event: MobileBridgeEvent.ThreadStreamEvent,
        syncNotifications: Boolean = true,
    ) {
        val active = _threadState.value
        val payload = event.eventJson
        when (payload.optString("update_type")) {
            "transcript_item_appended", "transcript_item_upserted" -> {
                val itemObj = payload.optJSONObject("item") ?: return
                val parsed = ModelParsers.parseSequencedTranscriptItem(itemObj)
                transcriptBySeq.putRealTranscriptItem(parsed)
                publishTranscript()
            }
            "stream_text_delta" -> {
                val itemId = payload.optString("item_id")
                val delta = payload.optString("delta")
                if (transcriptBySeq.applyStreamTextDelta(itemId, delta)) {
                    publishTranscript()
                }
            }
            "reasoning_delta" -> {
                val itemId = payload.optString("item_id")
                val delta = payload.optString("delta")
                val isSummary = payload.optBoolean("is_summary", false)
                if (transcriptBySeq.applyReasoningDelta(itemId, delta, isSummary)) {
                    publishTranscript()
                }
            }
            "tool_output_delta" -> {
                val itemId = payload.optString("item_id")
                val delta = payload.optString("delta")
                if (transcriptBySeq.applyToolOutputDelta(itemId, delta)) {
                    publishTranscript()
                }
            }
            "thread_state_updated" -> {
                val nextState = ModelParsers.parseThreadRunState(payload.opt("state"))
                _threadState.update { st ->
                    st.copy(summary = st.summary?.copy(state = nextState))
                }
                observeThreadRunStateTransition(
                    hostId = active.hostId,
                    threadId = active.threadId,
                    sharedWorkspaceId = active.sharedWorkspaceId,
                    nextState = nextState,
                    allowAutoDequeue = _threadState.value.pendingInteractions.isEmpty(),
                )
            }
            "thread_title_updated" -> {
                val title = payload.optString("title")
                if (title.isNotBlank()) {
                    _threadState.update { st ->
                        val updatedStack = st.detailStack.map { ref ->
                            if (ref.hostId == active.hostId && ref.threadId == active.threadId) {
                                ref.copy(title = title)
                            } else ref
                        }
                        st.copy(
                            summary = st.summary?.copy(title = title),
                            detailStack = updatedStack,
                        )
                    }
                }
            }
            "interaction_requested" -> {
                payload.optJSONObject("item")?.let { itemObj ->
                    val parsed = ModelParsers.parseSequencedTranscriptItem(itemObj)
                    transcriptBySeq.putRealTranscriptItem(parsed)
                }
                val nextState = ModelParsers.parseThreadRunState(payload.opt("state"))
                val pendingArr = payload.optJSONArray("pending_interactions")
                val pending = if (pendingArr != null) {
                    List(pendingArr.length()) { ModelParsers.parsePendingInteractionRef(pendingArr.getJSONObject(it)) }
                } else {
                    _threadState.value.pendingInteractions
                }
                _threadState.update { st ->
                    st.copy(
                        summary = st.summary?.copy(state = nextState, pendingInteractionCount = pending.size),
                        items = transcriptBySeq.values.toList(),
                        pendingInteractions = pending,
                    )
                }
                observeThreadRunStateTransition(
                    hostId = active.hostId,
                    threadId = active.threadId,
                    sharedWorkspaceId = active.sharedWorkspaceId,
                    nextState = nextState,
                    allowAutoDequeue = false,
                )
                // P1-R6-03 / P1-R7-04: Live `interaction_requested` MUST NOT cancel concrete slots OR
                // unconditionally cancel `2001` fallback (a newer NeedsAttention round may already have
                // posted F2 on IO; Service already atomically upgrades 2001 when concrete A/Q arrives!).
            }
            "interaction_resolved" -> {
                val interactionId = payload.optString("interaction_id")
                val label = ModelParsers.parseResolutionLabelFromEvent(payload.opt("resolution")) ?: "已处理"
                val nextState = ModelParsers.parseThreadRunState(payload.opt("state"))
                val pendingArr = payload.optJSONArray("pending_interactions")
                val pending = if (pendingArr != null) {
                    List(pendingArr.length()) { ModelParsers.parsePendingInteractionRef(pendingArr.getJSONObject(it)) }
                } else {
                    _threadState.value.pendingInteractions.filterNot { it.id == interactionId }
                }
                val key = transcriptBySeq.entries.lastOrNull {
                    val item = it.value.item
                    item is TranscriptItem.Interaction && item.card.id == interactionId
                }?.key
                if (key != null) {
                    val existing = transcriptBySeq[key]!!
                    val inter = existing.item as TranscriptItem.Interaction
                    transcriptBySeq[key] = existing.copy(
                        item = inter.copy(card = inter.card.copy(resolutionLabel = label))
                    )
                }
                _threadState.update { st ->
                    st.copy(
                        summary = st.summary?.copy(state = nextState, pendingInteractionCount = pending.size),
                        items = transcriptBySeq.values.toList(),
                        pendingInteractions = pending,
                    )
                }
                observeThreadRunStateTransition(
                    hostId = active.hostId,
                    threadId = active.threadId,
                    sharedWorkspaceId = active.sharedWorkspaceId,
                    nextState = nextState,
                    allowAutoDequeue = pending.isEmpty(),
                )
                // P1-R6-03 / P1-R7-04: Live `interaction_resolved` cancels ONLY the exact resolved
                // `interactionId` by identity; NEVER unconditionally cancels `2001` fallback so a
                // lagged resolved event cannot wipe a brand-new `NeedsAttention` fallback round F2!
                if (syncNotifications && interactionId.isNotBlank()) {
                    P4dNotificationHelper.cancelNotificationIfMatchingInteraction(
                        context = app,
                        hostId = active.hostId,
                        threadId = active.threadId,
                        interactionId = interactionId,
                    )
                }
            }
            "thread_view_lagged" -> {
                recoverLaggedTranscript(openGenerationCounter.get())
            }
            "context_proposals_updated" -> {
                val pushedArr = payload.optJSONArray("pending_proposals")
                val pendingCount = payload.optInt("pending_count", pushedArr?.length() ?: 0)
                if (pushedArr != null) {
                    val parsed = ModelParsers.parseContextProposalsList(pushedArr)
                    _threadState.update { st ->
                        if (st.hostId == active.hostId && st.threadId == active.threadId) {
                            st.copy(pendingContextProposals = parsed)
                        } else st
                    }
                } else if (pendingCount == 0) {
                    _threadState.update { st ->
                        if (st.hostId == active.hostId && st.threadId == active.threadId) {
                            st.copy(pendingContextProposals = emptyList())
                        } else st
                    }
                }
                val cur = _threadState.value
                if (cur.hostId == active.hostId &&
                    cur.threadId == active.threadId &&
                    cur.capabilities?.supportsContextProposals == true
                ) {
                    refreshPendingContextProposals(
                        hostId = cur.hostId,
                        threadId = cur.threadId,
                        sharedWorkspaceId = cur.sharedWorkspaceId,
                        expectedOpenGen = openGenerationCounter.get(),
                        capabilities = cur.capabilities,
                    )
                }
            }
            "pinned_outputs_updated" -> {
                val pushedArr = payload.optJSONArray("pinned_outputs")
                val parsed = ModelParsers.parsePinnedOutputsList(pushedArr)
                var applied = false
                _threadState.update { st ->
                    if (st.hostId == active.hostId && st.threadId == active.threadId) {
                        applied = true
                        st.copy(pinnedOutputs = parsed)
                    } else st
                }
                if (applied) {
                    pinnedOutputsEventSeq.incrementAndGet()
                }
            }
        }
    }

    /**
     * Strict multi-page catch-up for `thread_view_lagged` (`P1-R2-02`):
     * Propagates `CancellationException` directly, checks `(openGen, hostId, threadId)` after EVERY
     * suspension point (including ACK), and hands over cleanly to full tail resubscribe on overflow/failure.
     */
    private fun recoverLaggedTranscript(expectedGen: Long) {
        val active = _threadState.value
        val hostId = active.hostId
        val threadId = active.threadId
        val wsId = active.sharedWorkspaceId
        val subId = active.subscriptionId
        val epoch = active.connectionEpoch.takeIf { it > 0L }
        if (hostId.isBlank() || threadId.isBlank()) return

        fun isStillTarget(): Boolean =
            openGenerationCounter.get() == expectedGen &&
                _threadState.value.hostId == hostId &&
                _threadState.value.threadId == threadId

        transcriptRecoveryJob?.cancel()
        transcriptRecoveryJob = viewModelScope.launch {
            try {
                var cursorSeq = transcriptBySeq.lastRealSeqOrNull()?.minus(1L)?.coerceAtLeast(0L)
                var caughtUp = false
                for (step in 0 until MAX_CATCHUP_PAGES) {
                    if (!isStillTarget()) return@launch
                    val page = PeerClient.loadTranscriptSnapshot(
                        hostId = hostId,
                        threadId = threadId,
                        sharedWorkspaceId = wsId,
                        afterSeq = cursorSeq,
                        limit = 80,
                    )
                    if (!isStillTarget()) return@launch
                    page.items.forEach { transcriptBySeq.putRealTranscriptItem(it) }
                    publishTranscript()
                    val latest = page.latestSeq ?: page.items.maxOfOrNull { it.itemSeq }
                    if (!page.hasNewer || latest == null || latest == cursorSeq) {
                        caughtUp = !page.hasNewer
                        break
                    }
                    cursorSeq = latest
                }

                if (!isStillTarget()) return@launch
                if (caughtUp) {
                    val ackAfterSeq = transcriptBySeq.lastRealSeqOrNull()?.minus(1L)?.coerceAtLeast(0L)
                    val ackPage = PeerClient.loadTranscriptSnapshot(
                        hostId = hostId,
                        threadId = threadId,
                        sharedWorkspaceId = wsId,
                        afterSeq = ackAfterSeq,
                        limit = 40,
                        ackSubscriptionId = subId,
                        connectionEpoch = epoch,
                    )
                    if (!isStillTarget()) return@launch
                    ackPage.items.forEach { transcriptBySeq.putRealTranscriptItem(it) }
                    publishTranscript()
                    resubscribeActiveThread(
                        hostId = hostId,
                        threadId = threadId,
                        sharedWorkspaceId = wsId,
                        afterSeq = transcriptBySeq.lastRealSeqOrNull()?.minus(1L)?.coerceAtLeast(0L),
                    )
                } else {
                    resubscribeActiveThread(
                        hostId = hostId,
                        threadId = threadId,
                        sharedWorkspaceId = wsId,
                        afterSeq = null,
                    )
                }
            } catch (e: CancellationException) {
                throw e
            } catch (_: Throwable) {
                if (isStillTarget()) {
                    resubscribeActiveThread(
                        hostId = hostId,
                        threadId = threadId,
                        sharedWorkspaceId = wsId,
                        afterSeq = null,
                    )
                }
            }
        }
    }

    private fun publishTranscript() {
        _threadState.update { it.copy(items = transcriptBySeq.values.toList()) }
    }

    // -----------------------------------------------------------------------
    // Navigation, Ancestry Stack & Non-Destructive Deep Link (`P2-R2-03`)
    // -----------------------------------------------------------------------

    fun openPairing() {
        navigationGen.incrementAndGet()
        deepLinkJob?.cancel()
        deepLinkPreBuffer = null
        pairingPreviewGen.incrementAndGet()
        _pairingState.value = PairingUiState()
        _route.value = P4dRoute.Pairing
    }

    fun navigateHome() {
        navigationGen.incrementAndGet()
        flushPersistedScrollAnchors()
        closeFileViewer()
        closeSubSessionsSheet()
        cancelAllDetailBackgroundJobs()
        deepLinkJob?.cancel()
        deepLinkPreBuffer = null
        filesGen.incrementAndGet()
        filesDirReqGen.incrementAndGet()
        changesReqGen.incrementAndGet()
        unsubscribeActiveIfAny()
        openGenerationCounter.incrementAndGet()
        threadSubscribeReqGen.incrementAndGet()
        isSnapshotReady = false
        pendingSubBuffer = null
        detailInitialInitPending = false
        detailTargetInteractionId = null
        persistActiveDetailRoute(null, null, null)
        _route.value = P4dRoute.Home
        // P2-R4-02: Preserve loaded Home/Attention pages & scroll anchor when returning from Detail!
        refreshHome(preserveLoadedPages = true)
    }

    fun navigateBackInDetail() {
        if (_fileViewerState.value.isOpen) {
            closeFileViewer()
            return
        }
        if (_subSessionsState.value.isOpen) {
            closeSubSessionsSheet()
            return
        }
        val stack = _threadState.value.detailStack
        if (stack.size > 1) {
            val parentStack = stack.dropLast(1)
            val parent = parentStack.last()
            openThreadInternal(
                hostId = parent.hostId,
                threadId = parent.threadId,
                sharedWorkspaceId = parent.sharedWorkspaceId,
                knownStack = parentStack,
                knownTitle = parent.title,
            )
        } else {
            navigateHome()
        }
    }

    fun popToRootThread() {
        val stack = _threadState.value.detailStack
        val root = stack.firstOrNull()
        if (root == null || stack.size <= 1) {
            navigateHome()
            return
        }
        openThreadInternal(
            hostId = root.hostId,
            threadId = root.threadId,
            sharedWorkspaceId = root.sharedWorkspaceId,
            knownStack = listOf(root),
            knownTitle = root.title,
        )
    }

    fun navigateToAncestor(index: Int) {
        val stack = _threadState.value.detailStack
        if (index !in stack.indices) return
        if (index == stack.lastIndex) return
        val trimmed = stack.subList(0, index + 1)
        val target = trimmed.last()
        openThreadInternal(
            hostId = target.hostId,
            threadId = target.threadId,
            sharedWorkspaceId = target.sharedWorkspaceId,
            knownStack = trimmed,
            knownTitle = target.title,
        )
    }

    /**
     * Non-destructive strict deep-link navigation (`P1-R1-17` / `P2-R2-03` / `P1-R3-03` / `P1-R3-05` / `P1-R3-08`):
     * - Binds to the unified `navigationGen` & host `authGen` so ANY subsequent manual navigation or
     *   host switch invalidates an in-flight deep link instead of letting it overwrite the user's choice.
     * - Uses atomic JNI subscription handoff (`createdRef`) so cancellation mid-JNI never leaks a sub.
     * - Installs an isolated bounded `deepLinkPreBuffer` so live updates for target G arriving while
     *   another thread A is still visible are captured and replayed after installation.
     * - Carries optional `targetInteractionId` so clicking Approval A jumps directly to A and
     *   preserves concurrent Question Q or newer Approval A2 alerts (`P1-R4-06`).
     */
    fun openDeepLink(
        hostId: String,
        threadId: String,
        targetInteractionId: String? = null,
    ) {
        val cleanHost = hostId.trim()
        val cleanThread = threadId.trim()
        val cleanInteractionId = targetInteractionId?.trim()?.takeIf { it.isNotEmpty() }
        if (cleanHost.isEmpty() || cleanThread.isEmpty()) return
        val host = hostStore.findHost(cleanHost)
        if (host == null) {
            showToast("未找到已配对主机，无法打开该会话链接", P4dToastKind.Warning)
            return
        }
        P4dRelayForegroundService.startOrSync(app)
        val navGen = navigationGen.incrementAndGet()
        val startAuthGen = RemoteFileTransfer.currentHostAuthGeneration(cleanHost)
        deepLinkJob?.cancel()
        val preBuf = PendingStreamBuffer()
        deepLinkPreBuffer = DeepLinkBufferSlot(navGen, cleanHost, cleanThread, preBuf)

        deepLinkJob = viewModelScope.launch {
            val createdSubRef = AtomicReference<SubscribeThreadResult?>(null)
            var handedOff = false
            try {
                PeerClient.ensureInitialized(app)
                // P1-R7-01: Gate deep-link pre-subscription strictly on live Rust `connectionEpoch` +
                // `hostAuthGen` + `navigationGen` (NOT `capGen`, which a delayed same-epoch connected
                // event from `connectHost()` may bump!), and safely retry once if Rust rolled epochs!
                var verifiedSub: SubscribeThreadResult? = null
                var verifiedNotifVersion = 0L
                for (attempt in 0..1) {
                    val status = runCatching { PeerClient.hostConnectionStatus(cleanHost) }.getOrNull()
                    if (status?.connected != true) {
                        PeerClient.connectHost(host)
                    }
                    val preStatus = PeerClient.hostConnectionStatus(cleanHost)
                    if (!preStatus.connected) {
                        throw IllegalStateException("主机当前未连接")
                    }
                    val reqLiveEpoch = preStatus.connectionEpoch
                    val snapshotNotifVersion = P4dNotificationHelper.currentNotificationVersion()
                    if (navigationGen.get() != navGen ||
                        RemoteFileTransfer.currentHostAuthGeneration(cleanHost) != startAuthGen
                    ) {
                        return@launch
                    }
                    val sub = PeerClient.subscribeThread(
                        hostId = cleanHost,
                        threadId = cleanThread,
                        sharedWorkspaceId = null,
                        tailLimit = 60,
                        createdRef = createdSubRef,
                    )
                    if (navigationGen.get() != navGen ||
                        RemoteFileTransfer.currentHostAuthGeneration(cleanHost) != startAuthGen
                    ) {
                        return@launch
                    }
                    val postStatus = PeerClient.hostConnectionStatus(cleanHost)
                    // P1-R8-03: Re-check `navigationGen` & `startAuthGen` AFTER the final suspension point!
                    if (navigationGen.get() != navGen ||
                        RemoteFileTransfer.currentHostAuthGeneration(cleanHost) != startAuthGen
                    ) {
                        return@launch
                    }
                    val epochValid = postStatus.connected &&
                        postStatus.connectionEpoch == reqLiveEpoch &&
                        (sub.connectionEpoch == 0L || postStatus.connectionEpoch == 0L || sub.connectionEpoch == postStatus.connectionEpoch)
                    if (epochValid) {
                        verifiedSub = sub
                        verifiedNotifVersion = snapshotNotifVersion
                        break
                    }
                    // Epoch changed or dropped mid-subscribe: release orphan and retry once if still connected!
                    createdSubRef.getAndSet(null)?.let { orphan ->
                        PeerClient.unsubscribeThreadFireAndForget(
                            hostId = cleanHost,
                            subscriptionId = orphan.subscriptionId,
                            connectionEpoch = orphan.connectionEpoch.takeIf { it > 0L },
                        )
                    }
                    if (attempt == 1) {
                        throw IllegalStateException("连接已变更，无法打开该会话，请重试")
                    }
                }
                val sub = verifiedSub ?: throw IllegalStateException("无法建立会话订阅")
                // P1-R8-03: Final atomic check right before switching host or handing off subscription!
                if (navigationGen.get() != navGen ||
                    RemoteFileTransfer.currentHostAuthGeneration(cleanHost) != startAuthGen
                ) {
                    return@launch
                }

                // P1-R4-06: Defer notification reconciliation until AFTER catch-up & preBuffer replay
                // inside `installPreSubscribedDeepLinkThread` so newly arrived interactions are NEVER
                // prematurely cancelled by a stale pre-replay snapshot!
                if (selectedHostId.value != cleanHost) {
                    unsubscribeIndexIfAny()
                    hostStore.selectHost(cleanHost)
                    resetHomeAndSearchStateForHostSwitch()
                }
                createdSubRef.set(null)
                handedOff = true
                if (deepLinkPreBuffer?.navGen == navGen) {
                    deepLinkPreBuffer = null
                }
                installPreSubscribedDeepLinkThread(
                    hostId = cleanHost,
                    threadId = cleanThread,
                    sub = sub,
                    preBuffer = preBuf,
                    targetInteractionId = cleanInteractionId,
                    snapshotNotifVersion = verifiedNotifVersion,
                )
            } catch (e: CancellationException) {
                throw e
            } catch (_: Throwable) {
                if (navigationGen.get() != navGen) return@launch
                showToast("该会话不可访问、未授权或已归档", P4dToastKind.Warning)
                if (_route.value !is P4dRoute.Home && _route.value !is P4dRoute.ThreadDetail) {
                    navigateHome()
                } else if (_route.value is P4dRoute.Home &&
                    selectedHostId.value != null &&
                    _homeState.value.capabilities == null &&
                    !_homeState.value.isRefreshing
                ) {
                    // P1-R4-04: If cold-start init skipped Home refresh while this deep link was in flight,
                    // hydrate Home cleanly after the invalid deep link falls back to Home.
                    refreshHome()
                }
            } finally {
                if (deepLinkPreBuffer?.navGen == navGen) {
                    deepLinkPreBuffer = null
                }
                if (!handedOff) {
                    createdSubRef.getAndSet(null)?.let { orphan ->
                        PeerClient.unsubscribeThreadFireAndForget(
                            hostId = cleanHost,
                            subscriptionId = orphan.subscriptionId,
                            connectionEpoch = orphan.connectionEpoch.takeIf { it > 0L },
                        )
                    }
                }
            }
        }
    }

    private fun installPreSubscribedDeepLinkThread(
        hostId: String,
        threadId: String,
        sub: SubscribeThreadResult,
        preBuffer: PendingStreamBuffer,
        targetInteractionId: String?,
        snapshotNotifVersion: Long,
    ) {
        flushPersistedScrollAnchors()
        closeFileViewer()
        closeSubSessionsSheet()
        cancelAllDetailBackgroundJobs()
        filesGen.incrementAndGet()
        filesDirReqGen.incrementAndGet()
        changesReqGen.incrementAndGet()
        unsubscribeActiveIfAny()

        val openGen = openGenerationCounter.incrementAndGet()
        val reqGen = threadSubscribeReqGen.incrementAndGet()
        val installAuthGen = RemoteFileTransfer.currentHostAuthGeneration(hostId)
        val wsId = sub.thread.sharedWorkspaceId
        val initialStack = listOf(ThreadRef(hostId, threadId, wsId, sub.thread.title))

        transcriptBySeq.clear()
        sub.snapshot.items.forEach { transcriptBySeq.putRealTranscriptItem(it) }
        isSnapshotReady = false
        pendingSubBuffer = reqGen to preBuffer
        detailInitialInitPending = true
        detailTargetInteractionId = targetInteractionId

        val initialWillRestoreAnchor = targetInteractionId.isNullOrBlank() &&
            sub.pendingInteractions.isEmpty() &&
            getScrollAnchor(hostId, threadId)?.anchorItemSeq != null

        persistActiveDetailRoute(hostId, threadId, wsId)
        _route.value = P4dRoute.ThreadDetail(hostId, threadId, wsId)
        _filesState.value = FilesDrawerState()
        _threadState.value = ThreadDetailUiState(
            hostId = hostId,
            threadId = threadId,
            detailSessionRevision = detailSessionRevisionCounter.get(),
            sharedWorkspaceId = wsId,
            subscriptionId = sub.subscriptionId,
            connectionEpoch = sub.connectionEpoch,
            summary = sub.thread,
            detailStack = initialStack,
            pathComplete = true,
            isLoadingPath = true,
            items = transcriptBySeq.values.toList(),
            pendingInteractions = sub.pendingInteractions,
            hasMoreHistory = sub.snapshot.hasMore,
            isLoading = false,
            isRestoringAnchor = initialWillRestoreAnchor,
            isAccessRevokedOrInaccessible = false,
            // P1-R6-01: Keep restricted actions closed until fresh epoch-verified caps confirm!
            capabilities = null,
        )

        activeThreadSubscribeJob = viewModelScope.launch {
            try {
                // P1-R7-01 / P1-R8-01: Gate post-handoff deep-link setup on `(openGen, reqGen, authGen,
                // active subscription epoch)` rather than `capGen`, so E1's own delayed `connected=true`
                // confirmation (which clears pre-connect caps) never aborts cold-start deep-link setup!
                fun isInstallStillValid(): Boolean {
                    val cur = _threadState.value
                    return openGenerationCounter.get() == openGen &&
                        threadSubscribeReqGen.get() == reqGen &&
                        RemoteFileTransfer.currentHostAuthGeneration(hostId) == installAuthGen &&
                        cur.hostId == hostId &&
                        cur.threadId == threadId &&
                        cur.subscriptionId == sub.subscriptionId &&
                        cur.connectionEpoch == sub.connectionEpoch
                }
                if (sub.snapshot.hasNewer) {
                    val caught = catchUpNewerPagesIntoMap(
                        hostId = hostId,
                        threadId = threadId,
                        sharedWorkspaceId = wsId,
                        startLatestSeq = sub.snapshot.latestSeq ?: transcriptBySeq.lastRealSeqOrNull(),
                        targetMap = transcriptBySeq,
                        isStillValid = ::isInstallStillValid,
                    )
                    if (!isInstallStillValid()) return@launch
                    if (!caught) {
                        resubscribeActiveThread(hostId, threadId, wsId, afterSeq = null)
                        return@launch
                    }
                    publishTranscript()
                }

                // Replay any live stream events buffered during deep-link pre-auth & catch-up (`P1-R3-05`)
                isSnapshotReady = true
                if (pendingSubBuffer?.first == reqGen) {
                    pendingSubBuffer = null
                }
                val replayedResolvedIds = LinkedHashSet<String>()
                for (ev in preBuffer.events) {
                    val subMatches = ev.subscriptionId == 0L || ev.subscriptionId == sub.subscriptionId
                    val epochMatches = ev.connectionEpoch == 0L || sub.connectionEpoch == 0L || ev.connectionEpoch == sub.connectionEpoch
                    if (subMatches && epochMatches) {
                        if (ev.eventJson.optString("update_type") == "interaction_resolved") {
                            ev.eventJson.optString("interaction_id").takeIf { it.isNotBlank() }?.let(replayedResolvedIds::add)
                        }
                        // P1-R5-04 / P1-R6-03: Merge state only during replay; reconcile ONCE post-replay!
                        applyThreadStreamEvent(ev, syncNotifications = false)
                    }
                }
                if (preBuffer.overflowed) {
                    recoverLaggedTranscript(openGen)
                }

                // P1-R4-06 / P1-R6-03: Cancel exact replayed resolved IDs + clicked ID by identity,
                // then reconcile snapshot notifications strictly capped at `snapshotNotifVersion` so
                // newer notifications posted on IO after subscribe start are NEVER cancelled!
                val postReplayPending = _threadState.value.pendingInteractions
                for (resolvedId in replayedResolvedIds) {
                    P4dNotificationHelper.cancelNotificationIfMatchingInteraction(app, hostId, threadId, resolvedId)
                }
                if (!targetInteractionId.isNullOrBlank()) {
                    P4dNotificationHelper.cancelNotificationIfMatchingInteraction(
                        context = app,
                        hostId = hostId,
                        threadId = threadId,
                        interactionId = targetInteractionId,
                    )
                }
                syncThreadActionNotificationsForPending(
                    hostId = hostId,
                    threadId = threadId,
                    pending = postReplayPending,
                    maxVersionToCancel = snapshotNotifVersion,
                )

                // P1-R9-02: Acquire monotonic capability ownership so a superseded request A NEVER
                // wipes newer request B's success or skips B's ancestry path initialization!
                val capsOutcome = fetchDetailCapabilitiesOwned(
                    hostId = hostId,
                    threadId = threadId,
                    sharedWorkspaceId = wsId,
                    expectedOpenGen = openGen,
                )
                if (!isInstallStillValid()) return@launch

                detailInitialInitPending = false

                // P1-R3-08 / P1-R4-06 / P2-R4-01: Use POST-REPLAY pending set for interaction targeting,
                // or restore saved reading anchor if no pending target exists!
                if (postReplayPending.isNotEmpty() || !targetInteractionId.isNullOrBlank()) {
                    _threadState.update { it.copy(isRestoringAnchor = false) }
                    locatePendingJob?.cancel()
                    locatePendingJob = viewModelScope.launch {
                        locateTailOutsidePendingInteractions(
                            expectedGen = openGen,
                            maxPages = MAX_LOCATE_PENDING_PAGES,
                            jumpToFound = true,
                            targetInteractionId = targetInteractionId,
                        )
                    }
                } else {
                    val savedAnchor = getScrollAnchor(hostId, threadId)
                    if (savedAnchor?.anchorItemSeq != null) {
                        _threadState.update { it.copy(isRestoringAnchor = true) }
                        anchorRestoreJob?.cancel()
                        anchorRestoreJob = viewModelScope.launch {
                            restoreSavedScrollAnchorBySeq(expectedGen = openGen, saved = savedAnchor)
                        }
                    } else {
                        _threadState.update { it.copy(isRestoringAnchor = false) }
                    }
                }

                // Only act on ancestry/index if THIS request still owns capability calibration
                // (if superseded by B from `handleHostStateChanged`, B drives path & index cleanly!).
                if (!capsOutcome.superseded) {
                    val caps = capsOutcome.caps
                    if (caps?.supportsThreadIndex == true) {
                        scheduleThreadPathReload(hostId, threadId, openGen)
                        launch { ensureThreadIndexSubscription(hostId, caps) }
                    } else {
                        _threadState.update { it.copy(isLoadingPath = false) }
                    }
                    if (caps?.supportsContextProposals == true) {
                        refreshPendingContextProposals(
                            hostId = hostId,
                            threadId = threadId,
                            sharedWorkspaceId = wsId,
                            expectedOpenGen = openGen,
                            capabilities = caps,
                        )
                    }
                    if (caps?.supportsPinnedOutputs == true) {
                        refreshPinnedOutputs(
                            hostId = hostId,
                            threadId = threadId,
                            sharedWorkspaceId = wsId,
                            expectedOpenGen = openGen,
                            capabilities = caps,
                        )
                    } else {
                        _threadState.update { st ->
                            if (st.hostId == hostId && st.threadId == threadId && st.pinnedOutputs.isNotEmpty()) {
                                st.copy(pinnedOutputs = emptyList())
                            } else st
                        }
                    }
                }
            } catch (e: CancellationException) {
                throw e
            }
        }
    }

    // -----------------------------------------------------------------------
    // Pairing (`P1-R1-19`)
    // -----------------------------------------------------------------------

    fun updatePairingCode(code: String) {
        pairingPreviewGen.incrementAndGet()
        _pairingState.update {
            it.copy(
                codeInput = code,
                preview = null,
                previewedCode = null,
                isPreviewLoading = false,
                errorMessage = null,
            )
        }
    }

    fun resetPairingForRescan() {
        pairingPreviewGen.incrementAndGet()
        _pairingState.value = PairingUiState()
    }

    fun previewInvite(rawCode: String = _pairingState.value.codeInput) {
        val code = rawCode.trim()
        if (code.isEmpty()) {
            _pairingState.update { it.copy(errorMessage = "请输入或扫描配对码") }
            return
        }
        val gen = pairingPreviewGen.incrementAndGet()
        _pairingState.update {
            it.copy(
                codeInput = code,
                previewedCode = null,
                isPreviewLoading = true,
                errorMessage = null,
                preview = null,
            )
        }
        viewModelScope.launch {
            runCatching {
                PeerClient.ensureInitialized(app)
                PeerClient.previewInvite(code)
            }.onSuccess { preview ->
                if (pairingPreviewGen.get() != gen || _pairingState.value.codeInput.trim() != code) {
                    return@onSuccess
                }
                _pairingState.update {
                    it.copy(
                        isPreviewLoading = false,
                        preview = preview,
                        previewedCode = code,
                        errorMessage = null,
                    )
                }
            }.onFailure { err ->
                if (pairingPreviewGen.get() != gen) return@onFailure
                _pairingState.update {
                    it.copy(
                        isPreviewLoading = false,
                        preview = null,
                        previewedCode = null,
                        errorMessage = err.message ?: "解析配对码失败",
                    )
                }
            }
        }
    }

    fun confirmEnrollInvite() {
        val st = _pairingState.value
        val boundCode = st.previewedCode?.trim()
        val currentCode = st.codeInput.trim()
        if (st.preview == null || boundCode.isNullOrEmpty() || boundCode != currentCode) {
            _pairingState.update {
                it.copy(errorMessage = "配对码已修改，请先重新解析配对信息后再确认配对")
            }
            return
        }
        if (st.isEnrolling) return
        val expectedHostId = st.preview.issuerHostId
        val expectedCertFp = st.preview.issuerCertFp
        _pairingState.update { it.copy(isEnrolling = true, errorMessage = null) }
        viewModelScope.launch {
            runCatching {
                PeerClient.ensureInitialized(app)
                val host = PeerClient.enrollInvite(boundCode)
                if (expectedHostId.isNotBlank() && host.hostId != expectedHostId) {
                    throw IllegalStateException("配对返回的主机身份与预览不一致，已中止配对")
                }
                if (expectedCertFp.isNotBlank() && host.certSha256.isNotBlank() &&
                    !host.certSha256.equals(expectedCertFp, ignoreCase = true)
                ) {
                    throw IllegalStateException("配对返回的主机证书指纹与预览不一致，已中止配对")
                }
                hostStore.saveHost(host, select = true)
                PeerClient.connectHost(host)
                P4dRelayForegroundService.startOrSync(app)
                host
            }.onSuccess {
                pairingPreviewGen.incrementAndGet()
                _pairingState.value = PairingUiState()
                resetHomeAndSearchStateForHostSwitch()
                _route.value = P4dRoute.Home
                refreshHome()
            }.onFailure { err ->
                _pairingState.update {
                    it.copy(isEnrolling = false, errorMessage = err.message ?: "配对握手失败")
                }
            }
        }
    }

    // -----------------------------------------------------------------------
    // Hosts & Home (v2 Denoised Thread Index + Unified Attention Identity + Legacy)
    // -----------------------------------------------------------------------

    private fun resetHomeAndSearchStateForHostSwitch() {
        workspacesLoadedForHostId = null
        coldAnchorContinuationJob?.cancel()
        coldAnchorContinuationJob = null
        indexRefreshPendingAfterColdAnchor = false
        homeRefreshJob?.cancel()
        homeLoadMoreJob?.cancel()
        attentionRefreshJob?.cancel()
        attentionLoadMoreJob?.cancel()
        searchDebounceJob?.cancel()
        searchLoadMoreJob?.cancel()
        createThreadJob?.cancel()
        homeRefreshCounter.incrementAndGet()
        attentionRefreshCounter.incrementAndGet()
        attentionLoadMoreReqGen.incrementAndGet()
        searchRefreshCounter.incrementAndGet()
        homeLoadedPages = 1
        attentionLoadedPages = 1
        pendingColdStartHomeAnchor = null
        homeAnchorPersistJob?.cancel()
        homeAnchorPersistJob = null
        homeScrollAnchor = HomeScrollAnchor()
        persistHomeScrollAnchorNow(homeScrollAnchor)
        _homeState.value = HomeUiState()
        _searchState.value = SearchUiState()
        persistHomeFilterPrefs()
    }

    fun selectHost(hostId: String) {
        if (selectedHostId.value == hostId && _homeState.value.capabilities != null) return
        navigationGen.incrementAndGet()
        deepLinkJob?.cancel()
        deepLinkPreBuffer = null
        unsubscribeIndexIfAny()
        hostStore.selectHost(hostId)
        resetHomeAndSearchStateForHostSwitch()
        refreshHome()
    }

    fun showToast(text: String, kind: P4dToastKind = P4dToastKind.Information) {
        _toast.value = P4dToast(text = text, kind = kind)
    }

    fun dismissToast(id: Long) {
        if (_toast.value?.id == id) _toast.value = null
    }

    fun rememberSearch(term: String) {
        val clean = term.trim()
        if (clean.isEmpty()) return
        val next = (listOf(clean) + _searchHistory.value.filterNot { it == clean }).take(12)
        _searchHistory.value = next
        uiPrefs.edit().putString("search_history", next.joinToString("\n")).apply()
    }

    fun clearSearchHistory() {
        _searchHistory.value = emptyList()
        uiPrefs.edit().remove("search_history").apply()
    }

    fun reconnectHost(hostId: String) {
        val host = hostStore.findHost(hostId) ?: return
        viewModelScope.launch {
            runCatching {
                PeerClient.ensureInitialized(app)
                PeerClient.connectHost(host)
                P4dRelayForegroundService.startOrSync(app)
            }.onSuccess {
                showToast("已重新连接 ${host.displayName}", P4dToastKind.Success)
                if (selectedHostId.value == hostId) refreshHome(preserveLoadedPages = true)
            }.onFailure { err ->
                showToast(err.message ?: "重连失败", P4dToastKind.Error)
            }
        }
    }

    fun stopThreadById(hostId: String, threadId: String, sharedWorkspaceId: String?) {
        // WO-198: Manual stop immediately pauses auto-dequeue for this thread so queued messages
        // are never sent accidentally when the cancelled turn settles.
        _messageQueueState.update { it.pauseAutoDequeue(threadQueueKey(hostId, threadId)) }
        // P1-R4-03 / P1-R5-02: Query & verify host/epoch/authGen/capGen & workspace caps before stop!
        val startEpoch = currentHostEpoch(hostId)
        val startAuthGen = RemoteFileTransfer.currentHostAuthGeneration(hostId)
        val startCapGen = currentHostCapGen(hostId)
        viewModelScope.launch {
            val cached = getCachedCapabilities(hostId, sharedWorkspaceId)
            val capsAttempt = if (cached != null) Result.success(cached)
            else fetchAndStoreScopedCapabilities(hostId, sharedWorkspaceId)
            if (selectedHostId.value != hostId ||
                currentHostEpoch(hostId) != startEpoch ||
                currentHostCapGen(hostId) != startCapGen ||
                RemoteFileTransfer.currentHostAuthGeneration(hostId) != startAuthGen
            ) {
                showToast("主机连接或授权已变更，请重试", P4dToastKind.Warning)
                return@launch
            }
            val resolvedCaps = capsAttempt.getOrElse { err ->
                showToast(err.message ?: "获取工作区权限失败，请重试", P4dToastKind.Warning)
                return@launch
            }
            if (!resolvedCaps.canStop) {
                showToast("当前工作区未授予停止会话权限", P4dToastKind.Warning)
                return@launch
            }
            runCatching {
                PeerClient.stopThread(
                    hostId = hostId,
                    threadId = threadId,
                    sharedWorkspaceId = sharedWorkspaceId,
                )
            }.onSuccess {
                showToast("已发送停止指令", P4dToastKind.Information)
                if (selectedHostId.value == hostId) refreshThreadsOnly(preserveLoadedPages = true)
            }.onFailure { err ->
                showToast(err.message ?: "停止失败", P4dToastKind.Error)
            }
        }
    }

    fun removeHost(hostId: String) {
        navigationGen.incrementAndGet()
        deepLinkJob?.cancel()
        deepLinkPreBuffer = null
        viewModelScope.launch {
            if (activeIndexSub?.hostId == hostId) {
                unsubscribeIndexIfAny()
            }
            if (_fileViewerState.value.isOpen && _fileViewerState.value.hostId == hostId) {
                closeFileViewer()
            }
            if (_route.value is P4dRoute.ThreadDetail && (_route.value as P4dRoute.ThreadDetail).hostId == hostId) {
                closeSubSessionsSheet()
                cancelAllDetailBackgroundJobs()
                unsubscribeActiveIfAny()
                openGenerationCounter.incrementAndGet()
                persistActiveDetailRoute(null, null, null)
            }
            lastConnectedHostEpoch.remove(hostId)
            cancelAttachmentUploadsForHost(hostId)
            clearHostCapabilities(hostId)
            _messageQueueState.update { it.clearHost(hostId) }
            val hostPrefix = "$hostId:"
            lastObservedRunStateByThread.keys.removeAll { it.startsWith(hostPrefix) }
            RemoteFileTransfer.clearHostCache(app, hostId)
            com.pocket4d.mobile.ui.ChatImageThumbnailCache.clearHost(hostId)
            runCatching { PeerClient.disconnectHost(hostId) }
            hostStore.removeHost(hostId)
            resetHomeAndSearchStateForHostSwitch()
            if (hostStore.currentHosts().isEmpty()) {
                P4dRelayForegroundService.stop(app)
                _route.value = P4dRoute.Pairing
            } else {
                P4dRelayForegroundService.startOrSync(app)
                _route.value = P4dRoute.Home
                refreshHome()
            }
        }
    }

    fun selectWorkspace(workspaceId: String?) {
        coldAnchorContinuationJob?.cancel()
        coldAnchorContinuationJob = null
        indexRefreshPendingAfterColdAnchor = false
        attentionLoadMoreJob?.cancel()
        homeLoadedPages = 1
        attentionLoadedPages = 1
        pendingColdStartHomeAnchor = null
        _homeState.update {
            it.copy(
                selectedWorkspaceId = workspaceId,
                // P1-R3-02: Immediately clear stale Workspace A capabilities on switch!
                capabilities = null,
                capabilitiesError = null,
                nextCursor = null,
                hasMore = false,
                attentionNextCursor = null,
                attentionHasMore = false,
                attentionIsLoadingMore = false,
                isRestoringAnchor = false,
                pendingAnchorThreadId = null,
                pendingAnchorIndex = null,
            )
        }
        persistHomeFilterPrefs()
        refreshHome()
    }

    fun selectHarnessFilter(harness: String?) {
        coldAnchorContinuationJob?.cancel()
        coldAnchorContinuationJob = null
        indexRefreshPendingAfterColdAnchor = false
        homeLoadedPages = 1
        pendingColdStartHomeAnchor = null
        _homeState.update {
            it.copy(
                selectedHarness = harness,
                nextCursor = null,
                hasMore = false,
                isRestoringAnchor = false,
                pendingAnchorThreadId = null,
                pendingAnchorIndex = null,
            )
        }
        persistHomeFilterPrefs()
        refreshThreadsOnly()
    }

    fun selectHomeBoardMode(mode: HomeBoardMode) {
        if (_homeState.value.boardMode == mode) return
        coldAnchorContinuationJob?.cancel()
        coldAnchorContinuationJob = null
        indexRefreshPendingAfterColdAnchor = false
        homeLoadedPages = 1
        pendingColdStartHomeAnchor = null
        _homeState.update {
            it.copy(
                boardMode = mode,
                boardScope = if (it.boardScope == HomeBoardScope.ATTENTION) HomeBoardScope.ALL else it.boardScope,
                nextCursor = null,
                hasMore = false,
                isRestoringAnchor = false,
                pendingAnchorThreadId = null,
                pendingAnchorIndex = null,
            )
        }
        persistHomeFilterPrefs()
        refreshThreadsOnly()
    }

    fun selectHomeBoardScope(scope: HomeBoardScope) {
        if (_homeState.value.boardScope == scope) return
        // P2-R8-01: Cancel any in-flight batch-1 `homeRefreshJob` and bump `homeRefreshCounter`
        // BEFORE switching scope so an old main-board refresh can never write stale anchor/state!
        coldAnchorContinuationJob?.cancel()
        coldAnchorContinuationJob = null
        indexRefreshPendingAfterColdAnchor = false
        homeRefreshJob?.cancel()
        homeLoadMoreJob?.cancel()
        homeRefreshCounter.incrementAndGet()
        attentionLoadMoreJob?.cancel()
        homeLoadedPages = 1
        pendingColdStartHomeAnchor = null
        _homeState.update {
            it.copy(
                boardScope = scope,
                nextCursor = null,
                hasMore = false,
                isRefreshing = false,
                isLoadingMore = false,
                attentionIsLoadingMore = false,
                isRestoringAnchor = false,
                pendingAnchorThreadId = null,
                pendingAnchorIndex = null,
            )
        }
        persistHomeFilterPrefs()
        if (scope == HomeBoardScope.ATTENTION) {
            refreshAttentionList()
        } else {
            refreshThreadsOnly()
        }
    }

    fun setAttentionAllWorkspaces(allWorkspaces: Boolean) {
        if (_homeState.value.attentionAllWorkspaces == allWorkspaces) return
        coldAnchorContinuationJob?.cancel()
        coldAnchorContinuationJob = null
        indexRefreshPendingAfterColdAnchor = false
        attentionLoadMoreJob?.cancel()
        attentionLoadedPages = 1
        pendingColdStartHomeAnchor = null
        _homeState.update {
            it.copy(
                attentionAllWorkspaces = allWorkspaces,
                attentionNextCursor = null,
                attentionHasMore = false,
                attentionIsLoadingMore = false,
                isRestoringAnchor = false,
                pendingAnchorThreadId = null,
                pendingAnchorIndex = null,
            )
        }
        persistHomeFilterPrefs()
        refreshAttentionList()
    }

    fun resetHomeFilters() {
        val wsChanged = _homeState.value.selectedWorkspaceId != null
        coldAnchorContinuationJob?.cancel()
        coldAnchorContinuationJob = null
        indexRefreshPendingAfterColdAnchor = false
        attentionLoadMoreJob?.cancel()
        homeLoadedPages = 1
        attentionLoadedPages = 1
        pendingColdStartHomeAnchor = null
        _homeState.update {
            it.copy(
                selectedWorkspaceId = null,
                selectedHarness = null,
                boardMode = HomeBoardMode.MAIN,
                boardScope = HomeBoardScope.ALL,
                capabilities = if (wsChanged) null else it.capabilities,
                capabilitiesError = if (wsChanged) null else it.capabilitiesError,
                nextCursor = null,
                hasMore = false,
                attentionIsLoadingMore = false,
                isRestoringAnchor = false,
                pendingAnchorThreadId = null,
                pendingAnchorIndex = null,
            )
        }
        persistHomeFilterPrefs()
        if (wsChanged) refreshHome() else refreshThreadsOnly()
    }

    private data class AttentionQueryKey(
        val hostId: String,
        val workspaceId: String?,
    )

    private fun currentAttentionQueryKey(): AttentionQueryKey {
        val st = _homeState.value
        return AttentionQueryKey(
            hostId = selectedHostId.value.orEmpty(),
            workspaceId = if (st.attentionAllWorkspaces) null else st.selectedWorkspaceId,
        )
    }

    fun refreshHome(preserveLoadedPages: Boolean = false) {
        val hostId = selectedHostId.value ?: return
        val host = hostStore.findHost(hostId)
        coldAnchorContinuationJob?.cancel()
        coldAnchorContinuationJob = null
        homeRefreshJob?.cancel()
        homeLoadMoreJob?.cancel()
        attentionRefreshJob?.cancel()
        attentionLoadMoreJob?.cancel()
        val gen = homeRefreshCounter.incrementAndGet()
        val attnGen = attentionRefreshCounter.incrementAndGet()
        attentionLoadMoreReqGen.incrementAndGet()
        val startScrollGen = homeUserScrollGen.get()

        val initialSt = _homeState.value
        val candidateColdAnchor = pendingColdStartHomeAnchor?.takeIf { anchor ->
            anchor.hostId == hostId &&
                anchor.workspaceId == initialSt.selectedWorkspaceId &&
                anchor.harness == initialSt.selectedHarness &&
                anchor.boardMode == initialSt.boardMode &&
                anchor.boardScope == initialSt.boardScope &&
                anchor.attentionAllWorkspaces == initialSt.attentionAllWorkspaces
        }
        val usingColdAnchor = candidateColdAnchor != null
        val targetPages = when {
            usingColdAnchor && candidateColdAnchor!!.boardScope != HomeBoardScope.ATTENTION ->
                maxOf(if (preserveLoadedPages) homeLoadedPages else 1, candidateColdAnchor.loadedPages)
                    .coerceIn(1, MAX_PRESERVE_REFRESH_PAGES)
            preserveLoadedPages -> homeLoadedPages.coerceAtLeast(1)
            else -> {
                homeLoadedPages = 1
                1
            }
        }
        val targetAttnPages = when {
            usingColdAnchor && candidateColdAnchor!!.boardScope == HomeBoardScope.ATTENTION ->
                maxOf(if (preserveLoadedPages) attentionLoadedPages else 1, candidateColdAnchor.loadedPages)
                    .coerceIn(1, MAX_PRESERVE_REFRESH_PAGES)
            preserveLoadedPages -> attentionLoadedPages.coerceAtLeast(1)
            else -> {
                attentionLoadedPages = 1
                1
            }
        }
        // P1-R3-07 / P2-R4-03: Mark BOTH `isRefreshing = true` AND `attentionIsLoading = true` while
        // the joint refresh owns attention data so `loadMoreAttentionThreads()` cannot cross-commit!
        _homeState.update {
            it.copy(
                isRefreshing = true,
                isLoadingMore = false,
                attentionIsLoading = true,
                attentionIsLoadingMore = false,
                isRestoringAnchor = usingColdAnchor,
                pendingAnchorThreadId = if (usingColdAnchor) null else it.pendingAnchorThreadId,
                pendingAnchorIndex = if (usingColdAnchor) null else it.pendingAnchorIndex,
                errorMessage = null,
                capabilitiesError = null,
            )
        }

        homeRefreshJob = viewModelScope.launch {
            runCatching {
                PeerClient.ensureInitialized(app)
                val status = runCatching { PeerClient.hostConnectionStatus(hostId) }.getOrNull()
                if (status?.connected != true && host != null) {
                    PeerClient.connectHost(host)
                }
                val workspaces = PeerClient.listSharedWorkspaces(hostId)
                val selectedWs = _homeState.value.selectedWorkspaceId
                    ?.takeIf { id -> workspaces.any { it.sharedWorkspaceId == id } }
                val preLiveStatus = PeerClient.hostConnectionStatus(hostId)
                if (!preLiveStatus.connected) {
                    throw IllegalStateException("主机当前未连接")
                }
                val capLiveEpoch = preLiveStatus.connectionEpoch
                val capEpoch = currentHostEpoch(hostId)
                val capAuthGen = RemoteFileTransfer.currentHostAuthGeneration(hostId)
                val capGen = currentHostCapGen(hostId)
                val startedConnected = hostStatuses.value[hostId]?.connected != false
                // P2-R9-02: Publish verified workspace metadata immediately before slow multi-page
                // board fetches so switching to Attention mid-refresh never leaves `workspaces` empty!
                if (homeRefreshCounter.get() == gen &&
                    selectedHostId.value == hostId &&
                    currentHostCapGen(hostId) == capGen &&
                    RemoteFileTransfer.currentHostAuthGeneration(hostId) == capAuthGen
                ) {
                    workspacesLoadedForHostId = hostId
                    _homeState.update { cur ->
                        if (selectedHostId.value == hostId) {
                            cur.copy(workspaces = workspaces)
                        } else cur
                    }
                }
                val capsResult = fetchAndStoreScopedCapabilities(hostId, selectedWs)
                val caps = capsResult.getOrNull()
                val capsErr = capsResult.exceptionOrNull()?.message

                val st = _homeState.value
                val attnWs = if (st.attentionAllWorkspaces) null else selectedWs
                val attnKey = AttentionQueryKey(hostId, attnWs)

                if (caps == null) {
                    return@runCatching HomeRefreshBundle(
                        workspaces = workspaces,
                        selectedWorkspaceId = selectedWs,
                        queryHarness = st.selectedHarness,
                        queryMode = st.boardMode,
                        queryScope = st.boardScope,
                        caps = null,
                        capsError = capsErr ?: "获取主机能力配置失败，请重试",
                        capLiveEpoch = capLiveEpoch,
                        capEpoch = capEpoch,
                        capAuthGen = capAuthGen,
                        capGen = capGen,
                        startedConnected = startedConnected,
                        mainPage = null,
                        boardPage = null,
                        attentionKey = attnKey,
                        attentionPage = null,
                        attentionErr = null,
                        appliedColdAnchor = null,
                        visibleReadingAnchor = null,
                    )
                }

                ensureThreadIndexSubscription(hostId, caps)

                // P2-R5-01 / P2-R8-03 / P2-R9-04: Cold-start anchor applies ONLY if workspace normalization
                // preserved the same scope; for `preserveLoadedPages`, cover visible reading anchor across
                // full 100-page batch budget (so +150 head insertions still hit target!) and continue if >100 pages!
                val effectiveColdAnchor = candidateColdAnchor?.takeIf {
                    usingColdAnchor &&
                        it.workspaceId == selectedWs &&
                        it.harness == st.selectedHarness &&
                        it.boardMode == st.boardMode &&
                        it.boardScope == st.boardScope &&
                        it.attentionAllWorkspaces == st.attentionAllWorkspaces
                }
                val visibleReadingAnchor = if (effectiveColdAnchor == null && preserveLoadedPages) {
                    homeScrollAnchor.takeIf { a ->
                        a.hostId == hostId &&
                            a.workspaceId == selectedWs &&
                            a.harness == st.selectedHarness &&
                            a.boardMode == st.boardMode &&
                            a.boardScope == st.boardScope &&
                            a.attentionAllWorkspaces == st.attentionAllWorkspaces &&
                            (a.anchorThreadId != null || a.loadedPages > MAX_DEEP_REFRESH_PAGES)
                    }
                } else null
                val boardTargetAnchorId = (effectiveColdAnchor ?: visibleReadingAnchor)
                    ?.takeIf { it.boardScope != HomeBoardScope.ATTENTION }
                    ?.anchorThreadId
                val attnTargetAnchorId = (effectiveColdAnchor ?: visibleReadingAnchor)
                    ?.takeIf { it.boardScope == HomeBoardScope.ATTENTION }
                    ?.anchorThreadId
                val isRefreshStillActive = {
                    homeRefreshCounter.get() == gen &&
                        selectedHostId.value == hostId &&
                        currentHostCapGen(hostId) == capGen
                }

                val boardAnchorUpdatedAtMs = visibleReadingAnchor
                    ?.takeIf { effectiveColdAnchor == null && it.boardScope != HomeBoardScope.ATTENTION }
                    ?.anchorUpdatedAtMs
                val boardExtraPages = when {
                    effectiveColdAnchor != null && boardTargetAnchorId != null -> 2
                    visibleReadingAnchor != null && boardTargetAnchorId != null -> MAX_ANCHOR_SHIFT_EXTRA_PAGES
                    else -> 0
                }
                val boardRefreshBudget = if (effectiveColdAnchor != null) {
                    MAX_PRESERVE_REFRESH_PAGES
                } else {
                    targetPages + boardExtraPages
                }
                val boardPage = fetchBoardPagesMulti(
                    hostId = hostId,
                    caps = caps,
                    workspaceId = selectedWs,
                    harness = st.selectedHarness,
                    mode = st.boardMode,
                    scope = st.boardScope,
                    pageCount = if (effectiveColdAnchor != null && effectiveColdAnchor.boardScope != HomeBoardScope.ATTENTION) {
                        effectiveColdAnchor.loadedPages.coerceIn(1, MAX_PRESERVE_REFRESH_PAGES)
                    } else targetPages,
                    maxPagesBudget = boardRefreshBudget,
                    targetAnchorThreadId = boardTargetAnchorId,
                    targetAnchorUpdatedAtMs = boardAnchorUpdatedAtMs,
                    maxExtraAnchorPages = boardExtraPages,
                    isStillValid = isRefreshStillActive,
                )
                val mainPage = if (st.boardMode == HomeBoardMode.MAIN && st.boardScope == HomeBoardScope.ALL && st.selectedHarness == null) {
                    boardPage
                } else {
                    runCatching {
                        fetchBoardPagesMulti(
                            hostId = hostId,
                            caps = caps,
                            workspaceId = selectedWs,
                            harness = null,
                            mode = HomeBoardMode.MAIN,
                            scope = HomeBoardScope.ALL,
                            pageCount = if (preserveLoadedPages) targetPages else 1,
                            maxPagesBudget = MAX_DEEP_REFRESH_PAGES,
                            isStillValid = isRefreshStillActive,
                        )
                    }.getOrNull()
                }
                val attnExtraPages = when {
                    effectiveColdAnchor != null && attnTargetAnchorId != null -> 2
                    visibleReadingAnchor != null && attnTargetAnchorId != null -> MAX_ANCHOR_SHIFT_EXTRA_PAGES
                    else -> 0
                }
                val attnRefreshBudget = if (effectiveColdAnchor != null) {
                    MAX_PRESERVE_REFRESH_PAGES
                } else {
                    targetAttnPages + attnExtraPages
                }
                val attnResult = runCatching {
                    fetchAttentionPagesMulti(
                        hostId = hostId,
                        caps = caps,
                        workspaceId = attnWs,
                        pageCount = if (effectiveColdAnchor != null && effectiveColdAnchor.boardScope == HomeBoardScope.ATTENTION) {
                            effectiveColdAnchor.loadedPages.coerceIn(1, MAX_PRESERVE_REFRESH_PAGES)
                        } else targetAttnPages,
                        maxPagesBudget = attnRefreshBudget,
                        targetAnchorThreadId = attnTargetAnchorId,
                        useSortBoundaryStop = effectiveColdAnchor == null && visibleReadingAnchor != null,
                        maxExtraAnchorPages = attnExtraPages,
                        isStillValid = isRefreshStillActive,
                    )
                }
                val postLiveStatus = PeerClient.hostConnectionStatus(hostId)
                if (!postLiveStatus.connected || postLiveStatus.connectionEpoch != capLiveEpoch) {
                    throw IllegalStateException("主机连接已断开或已换代")
                }
                HomeRefreshBundle(
                    workspaces = workspaces,
                    selectedWorkspaceId = selectedWs,
                    queryHarness = st.selectedHarness,
                    queryMode = st.boardMode,
                    queryScope = st.boardScope,
                    caps = caps,
                    capsError = null,
                    capLiveEpoch = capLiveEpoch,
                    capEpoch = capEpoch,
                    capAuthGen = capAuthGen,
                    capGen = capGen,
                    startedConnected = startedConnected,
                    mainPage = mainPage,
                    boardPage = boardPage,
                    attentionKey = attnKey,
                    attentionPage = attnResult.getOrNull(),
                    attentionErr = attnResult.exceptionOrNull()?.message,
                    appliedColdAnchor = effectiveColdAnchor,
                    visibleReadingAnchor = visibleReadingAnchor,
                )
            }.onSuccess { bundle ->
                if (homeRefreshCounter.get() != gen || selectedHostId.value != hostId) {
                    if (attentionRefreshCounter.get() == attnGen) {
                        _homeState.update { it.copy(attentionIsLoading = false, attentionIsLoadingMore = false) }
                    }
                    return@onSuccess
                }
                // P1-R5-02: Re-verify host connection/epoch/capGen/authGen RIGHT AT FINAL COMMIT!
                val stillValidConn = currentHostEpoch(hostId) == bundle.capEpoch &&
                    currentHostCapGen(hostId) == bundle.capGen &&
                    RemoteFileTransfer.currentHostAuthGeneration(hostId) == bundle.capAuthGen &&
                    !(bundle.startedConnected && hostStatuses.value[hostId]?.connected == false)
                if (!stillValidConn) {
                    _homeState.update {
                        it.copy(
                            capabilities = null,
                            isRefreshing = false,
                            isLoadingMore = false,
                            isRestoringAnchor = false,
                            attentionIsLoading = if (attentionRefreshCounter.get() == attnGen) false else it.attentionIsLoading,
                            attentionIsLoadingMore = if (attentionRefreshCounter.get() == attnGen) false else it.attentionIsLoadingMore,
                        )
                    }
                    return@onSuccess
                }

                val prevSelectedWs = _homeState.value.selectedWorkspaceId
                val wsNormalized = prevSelectedWs != bundle.selectedWorkspaceId
                if (bundle.caps == null) {
                    // P2-R8-02: Preserve `pendingColdStartHomeAnchor` on transient capability failure
                    // (`!wsNormalized`) so retrying/reconnecting still restores the saved deep page!
                    if (wsNormalized) {
                        pendingColdStartHomeAnchor = null
                        indexRefreshPendingAfterColdAnchor = false
                    }
                    // P2-R6-04: When workspace disappeared & normalized to null, invalidate any stale
                    // concurrent standalone attention request still querying the old workspace!
                    val takeoverStaleWsAttn = wsNormalized && !_homeState.value.attentionAllWorkspaces
                    if (takeoverStaleWsAttn) {
                        attentionRefreshJob?.cancel()
                        attentionLoadMoreJob?.cancel()
                        attentionRefreshCounter.incrementAndGet()
                        attentionLoadMoreReqGen.incrementAndGet()
                    }
                    _homeState.update { st ->
                        val canClearAttn = takeoverStaleWsAttn || attentionRefreshCounter.get() == attnGen
                        st.copy(
                            workspaces = bundle.workspaces,
                            selectedWorkspaceId = bundle.selectedWorkspaceId,
                            capabilities = null,
                            capabilitiesError = bundle.capsError,
                            attentionRows = if (canClearAttn && wsNormalized) emptyList() else st.attentionRows,
                            attentionNextCursor = if (canClearAttn && wsNormalized) null else st.attentionNextCursor,
                            attentionHasMore = if (canClearAttn && wsNormalized) false else st.attentionHasMore,
                            attentionThreadCount = if (canClearAttn && wsNormalized) 0 else st.attentionThreadCount,
                            attentionCountIsExact = if (canClearAttn && wsNormalized) true else st.attentionCountIsExact,
                            attentionError = if (canClearAttn && wsNormalized) null else st.attentionError,
                            isRefreshing = false,
                            isLoadingMore = false,
                            isRestoringAnchor = false,
                            attentionIsLoading = if (canClearAttn) false else st.attentionIsLoading,
                            attentionIsLoadingMore = if (canClearAttn) false else st.attentionIsLoadingMore,
                            errorMessage = bundle.capsError,
                        )
                    }
                    if (wsNormalized) {
                        persistHomeFilterPrefs()
                    }
                    return@onSuccess
                }

                // P2-R6-04: If workspace disappeared and an independent `refreshAttentionList()`
                // concurrently grabbed attention ownership for the old workspace, cancel it cleanly
                // and atomically commit our fresh normalized `(hostId, null)` attention bundle!
                val takeoverStaleWsAttn = wsNormalized &&
                    !_homeState.value.attentionAllWorkspaces &&
                    attentionRefreshCounter.get() != attnGen
                if (takeoverStaleWsAttn) {
                    attentionRefreshJob?.cancel()
                    attentionLoadMoreJob?.cancel()
                    attentionRefreshCounter.incrementAndGet()
                    attentionLoadMoreReqGen.incrementAndGet()
                }
                val board = bundle.boardPage!!
                val main = bundle.mainPage
                val attn = bundle.attentionPage
                var needsAnchorContinuation = false
                var continuationCursor: String? = null
                var continuationIsAttention = false
                var continuationAnchor: HomeScrollAnchor? = null
                var preserveFailedAttnAnchor = false

                _homeState.update { st ->
                    // P2-R7-04: Always install the server's authoritative fresh prefix + `freshNextCursor`
                    // (NEVER splice unscanned stale tails or inherit stale `hasMore = false`!).
                    homeLoadedPages = board.fetchedPages

                    // P2-R5-03 / P2-R6-04: Compare against normalized `bundle.selectedWorkspaceId` (and
                    // allow takeover if we just cancelled a stale concurrent old-workspace attention job!).
                    val expectedNormalizedAttnKey = AttentionQueryKey(
                        hostId = hostId,
                        workspaceId = if (st.attentionAllWorkspaces) null else bundle.selectedWorkspaceId,
                    )
                    val canWriteAttention = (takeoverStaleWsAttn || attentionRefreshCounter.get() == attnGen) &&
                        expectedNormalizedAttnKey == bundle.attentionKey

                    val attnUpdate = if (canWriteAttention) {
                        val freshAttnRows = if (bundle.attentionErr == null && attn != null) attn.rows else emptyList()
                        val freshAttnCursor = if (bundle.attentionErr == null && attn != null) attn.nextCursor else null
                        val freshAttnHasMore = freshAttnCursor != null
                        attentionLoadedPages = if (bundle.attentionErr == null && attn != null) attn.fetchedPages else 1

                        val sameScopeAuthoritativeCount = if (bundle.attentionKey.workspaceId == bundle.selectedWorkspaceId) {
                            board.attentionCount ?: main?.attentionCount
                        } else null
                        val resolvedCount = sameScopeAuthoritativeCount
                            ?: attn?.attentionCount?.takeIf { !attn.isLegacy }
                            ?: freshAttnRows.size
                        val exact = sameScopeAuthoritativeCount != null ||
                            (attn?.attentionCount != null && !attn.isLegacy) ||
                            (bundle.attentionErr == null && !freshAttnHasMore)
                        st.copy(
                            attentionRows = freshAttnRows,
                            attentionNextCursor = freshAttnCursor,
                            attentionHasMore = freshAttnHasMore,
                            attentionError = bundle.attentionErr,
                            attentionThreadCount = resolvedCount,
                            attentionCountIsExact = exact,
                            attentionIsLoading = false,
                            attentionIsLoadingMore = false,
                        )
                    } else st

                    // P2-R5-01 / P2-R6-02 / P2-R7-03 / P2-R8-01 / P2-R9-03 / P2-R9-04:
                    // Re-verify cold anchor OR >100-page visible reading anchor right before commit!
                    val appliedAnchor = bundle.appliedColdAnchor?.takeIf { anchor ->
                        pendingColdStartHomeAnchor == anchor &&
                            anchor.hostId == hostId &&
                            anchor.workspaceId == bundle.selectedWorkspaceId &&
                            anchor.harness == st.selectedHarness &&
                            anchor.boardMode == st.boardMode &&
                            anchor.boardScope == st.boardScope &&
                            anchor.attentionAllWorkspaces == st.attentionAllWorkspaces &&
                            (st.boardScope != HomeBoardScope.ATTENTION || canWriteAttention)
                    }
                    val activeVisibleAnchor = if (appliedAnchor == null) {
                        bundle.visibleReadingAnchor?.takeIf { anchor ->
                            anchor.hostId == hostId &&
                                anchor.workspaceId == bundle.selectedWorkspaceId &&
                                anchor.harness == st.selectedHarness &&
                                anchor.boardMode == st.boardMode &&
                                anchor.boardScope == st.boardScope &&
                                anchor.attentionAllWorkspaces == st.attentionAllWorkspaces &&
                                (st.boardScope != HomeBoardScope.ATTENTION || canWriteAttention)
                        }
                    } else null
                    val boardScopeStillMatches = st.selectedHarness == bundle.queryHarness &&
                        st.boardMode == bundle.queryMode &&
                        st.boardScope == bundle.queryScope
                    val isAttnAnchor = st.boardScope == HomeBoardScope.ATTENTION
                    val attnBatchFailed = isAttnAnchor && bundle.attentionErr != null
                    if (appliedAnchor != null && attnBatchFailed) {
                        // P2-R9-03: Attention batch-1 failure is retryable — NEVER consume anchor!
                        preserveFailedAttnAnchor = true
                    }
                    // P2-R10-02: ONLY genuine cold-start anchors (`appliedAnchor`) may continue into
                    // `continueColdStartHomeAnchorFetch` or hold `pendingColdStartHomeAnchor`!
                    // Ordinary background refreshes NEVER promote vanished visible rows into cold recovery.
                    val activeRowsForAnchor = if (isAttnAnchor) attnUpdate.attentionRows else board.rows
                    val activeHasMore = if (isAttnAnchor) attnUpdate.attentionHasMore else board.hasMore
                    val activeNextCursor = if (isAttnAnchor) attnUpdate.attentionNextCursor else board.nextCursor
                    val activePagesLoaded = if (isAttnAnchor) attentionLoadedPages else homeLoadedPages
                    val coldTargetFound = appliedAnchor?.anchorThreadId?.let { tid ->
                        activeRowsForAnchor.any { it.summary.threadId == tid }
                    } ?: (appliedAnchor != null && activePagesLoaded >= appliedAnchor.loadedPages)
                    val shouldContinue = appliedAnchor != null &&
                        !attnBatchFailed &&
                        !coldTargetFound &&
                        activeHasMore &&
                        !activeNextCursor.isNullOrBlank()
                    if (shouldContinue) {
                        needsAnchorContinuation = true
                        continuationCursor = activeNextCursor
                        continuationIsAttention = isAttnAnchor
                        continuationAnchor = appliedAnchor
                    }
                    // P2-R10-03: For ordinary background refresh, ONLY emit scroll compensation when
                    // the user has NOT actively scrolled during this refresh AND the primary row shifted!
                    val userScrolledDuringRefresh = homeUserScrollGen.get() != startScrollGen
                    val prevRowsForAnchor = if (isAttnAnchor) st.attentionRows else st.indexRows
                    val visibleRowShifted = !userScrolledDuringRefresh &&
                        activeVisibleAnchor?.anchorThreadId?.let { tid ->
                            val newIdx = activeRowsForAnchor.indexOfFirst { it.summary.threadId == tid }
                            val prevIdx = prevRowsForAnchor.indexOfFirst { it.summary.threadId == tid }
                            newIdx >= 0 && prevIdx >= 0 && newIdx != prevIdx
                        } == true
                    val emitColdAnchor = appliedAnchor != null &&
                        !attnBatchFailed &&
                        !shouldContinue &&
                        activeRowsForAnchor.isNotEmpty()
                    val emitBgAnchor = !emitColdAnchor &&
                        activeVisibleAnchor != null &&
                        !attnBatchFailed &&
                        visibleRowShifted
                    val emitAnchorTarget = when {
                        emitColdAnchor -> appliedAnchor
                        emitBgAnchor -> activeVisibleAnchor
                        else -> null
                    }

                    // P2-R12-03: If the user has NOT scrolled, scope did not change, and an
                    // unconsumed background adjustment target is still present in the fresh list,
                    // preserve it across back-to-back background refreshes (e.g. while on Settings tab).
                    val keepExistingBgPending = !emitColdAnchor &&
                        !emitBgAnchor &&
                        !wsNormalized &&
                        boardScopeStillMatches &&
                        !userScrolledDuringRefresh &&
                        st.pendingAnchorIsBackgroundAdjust &&
                        st.pendingAnchorThreadId != null &&
                        !attnBatchFailed &&
                        activeRowsForAnchor.any { it.summary.threadId == st.pendingAnchorThreadId }
                    val nextPendingThreadId = emitAnchorTarget?.anchorThreadId
                        ?: if (keepExistingBgPending) st.pendingAnchorThreadId else null
                    val nextPendingIndex = emitAnchorTarget?.firstVisibleIndex
                        ?: if (keepExistingBgPending) st.pendingAnchorIndex else null
                    val nextPendingOffset = when {
                        emitAnchorTarget != null -> emitAnchorTarget.firstVisibleOffset
                        keepExistingBgPending -> st.pendingAnchorOffset
                        else -> 0
                    }
                    val nextPendingIsBg = emitBgAnchor || keepExistingBgPending

                    // P2-R12-01 / P2-R13-01: At final commit, ONLY install capabilities verified in
                    // `capabilityCache` for this exact `(hostId, capEpoch, capGen, selectedWorkspaceId,
                    // capLiveEpoch)` at or above `scopeHighWater`. NEVER fall back to historical
                    // `bundle.caps` (even when ForegroundService connection status lags Rust reconnect!).
                    val scopeHighWater = capabilityScopeMinAllowedGen[hostId to bundle.selectedWorkspaceId] ?: 0L
                    val latestCacheEntry = capabilityCache[CapabilityScopeKey(hostId, bundle.capEpoch, bundle.capGen, bundle.selectedWorkspaceId)]
                    val finalHomeCaps = latestCacheEntry
                        ?.takeIf { entry ->
                            entry.scopeReqGen >= scopeHighWater &&
                                (bundle.capLiveEpoch == 0L || entry.liveEpoch == bundle.capLiveEpoch)
                        }
                        ?.caps

                    attnUpdate.copy(
                        workspaces = bundle.workspaces,
                        selectedWorkspaceId = bundle.selectedWorkspaceId,
                        capabilities = finalHomeCaps,
                        capabilitiesError = if (finalHomeCaps != null) null else st.capabilitiesError,
                        mainRows = main?.rows ?: st.mainRows,
                        mainHasMore = main?.hasMore ?: st.mainHasMore,
                        indexRows = if (boardScopeStillMatches) board.rows else st.indexRows,
                        nextCursor = if (boardScopeStillMatches) board.nextCursor else st.nextCursor,
                        hasMore = if (boardScopeStillMatches) board.hasMore else st.hasMore,
                        unclassifiedCount = board.unclassifiedCount ?: main?.unclassifiedCount ?: st.unclassifiedCount,
                        automationCount = board.automationCount ?: main?.automationCount ?: st.automationCount,
                        isLegacyHost = board.isLegacy,
                        isRefreshing = false,
                        isLoadingMore = false,
                        isRestoringAnchor = shouldContinue,
                        pendingAnchorThreadId = nextPendingThreadId,
                        pendingAnchorIndex = nextPendingIndex,
                        pendingAnchorOffset = nextPendingOffset,
                        pendingAnchorIsBackgroundAdjust = nextPendingIsBg,
                        errorMessage = null,
                    )
                }
                if (wsNormalized) {
                    persistHomeFilterPrefs()
                }
                if (needsAnchorContinuation && continuationAnchor != null && !continuationCursor.isNullOrBlank()) {
                    continueColdStartHomeAnchorFetch(
                        hostId = hostId,
                        caps = bundle.caps,
                        anchor = continuationAnchor!!,
                        startCursor = continuationCursor!!,
                        isAttentionScope = continuationIsAttention,
                        expectedHomeGen = gen,
                        expectedAttnGen = attentionRefreshCounter.get(),
                        expectedCapGen = bundle.capGen,
                        expectedEpoch = bundle.capEpoch,
                        expectedAuthGen = bundle.capAuthGen,
                        startedConnected = bundle.startedConnected,
                    )
                } else if (!preserveFailedAttnAnchor) {
                    pendingColdStartHomeAnchor = null
                    if (indexRefreshPendingAfterColdAnchor) {
                        indexRefreshPendingAfterColdAnchor = false
                        if (selectedHostId.value == hostId && _route.value is P4dRoute.Home) {
                            refreshThreadsOnly(preserveLoadedPages = true)
                        }
                    }
                }
            }.onFailure { err ->
                if (homeRefreshCounter.get() != gen || selectedHostId.value != hostId) {
                    if (attentionRefreshCounter.get() == attnGen) {
                        _homeState.update { it.copy(attentionIsLoading = false, attentionIsLoadingMore = false) }
                    }
                    return@onFailure
                }
                _homeState.update {
                    it.copy(
                        isRefreshing = false,
                        isLoadingMore = false,
                        isRestoringAnchor = false,
                        attentionIsLoading = if (attentionRefreshCounter.get() == attnGen) false else it.attentionIsLoading,
                        attentionIsLoadingMore = if (attentionRefreshCounter.get() == attnGen) false else it.attentionIsLoadingMore,
                        errorMessage = err.message ?: "刷新失败",
                    )
                }
            }
        }
    }

    /**
     * P2-R6-02 / P2-R7-02 / P2-R7-03: Continues cold-start deep-page anchor hydration past the
     * initial 25-page batch, bound strictly to the exact query identity & `pendingColdStartHomeAnchor`:
     * - Completes & clears anchor ONLY when target is hit or server confirms end-of-list (`cursor == null`).
     * - On per-batch 25-page budget pause OR retryable error, PRESERVES `pendingColdStartHomeAnchor`
     *   and releases `isRestoringAnchor = false` so user can resume via "加载更多" or retry!
     */
    private fun continueColdStartHomeAnchorFetch(
        hostId: String,
        caps: RemoteCapabilities,
        anchor: HomeScrollAnchor,
        startCursor: String,
        isAttentionScope: Boolean,
        expectedHomeGen: Long,
        expectedAttnGen: Long,
        expectedCapGen: Long,
        expectedEpoch: Long,
        expectedAuthGen: Long,
        startedConnected: Boolean,
    ) {
        val expectedQuery = HomeQueryKey(
            hostId = hostId,
            workspaceId = anchor.workspaceId,
            harness = anchor.harness,
            mode = anchor.boardMode,
            scope = anchor.boardScope,
        )
        coldAnchorContinuationJob?.cancel()
        coldAnchorContinuationJob = viewModelScope.launch {
            fun isStillValid(): Boolean {
                val st = _homeState.value
                val curQuery = HomeQueryKey(
                    hostId = selectedHostId.value.orEmpty(),
                    workspaceId = st.selectedWorkspaceId,
                    harness = st.selectedHarness,
                    mode = st.boardMode,
                    scope = st.boardScope,
                )
                return pendingColdStartHomeAnchor == anchor &&
                    curQuery == expectedQuery &&
                    st.attentionAllWorkspaces == anchor.attentionAllWorkspaces &&
                    homeRefreshCounter.get() == expectedHomeGen &&
                    (!isAttentionScope || attentionRefreshCounter.get() == expectedAttnGen) &&
                    currentHostEpoch(hostId) == expectedEpoch &&
                    currentHostCapGen(hostId) == expectedCapGen &&
                    RemoteFileTransfer.currentHostAuthGeneration(hostId) == expectedAuthGen &&
                    !(startedConnected && hostStatuses.value[hostId]?.connected == false)
            }

            var cursor: String? = startCursor
            var batchPages = 0
            var reachedTarget = false
            try {
                while (!cursor.isNullOrBlank() && batchPages < MAX_PRESERVE_REFRESH_PAGES && isStillValid()) {
                    val st = _homeState.value
                    val page = if (isAttentionScope) {
                        val attnWs = if (st.attentionAllWorkspaces) null else st.selectedWorkspaceId
                        fetchAttentionPage(hostId, caps, attnWs, cursor)
                    } else {
                        fetchBoardPage(
                            hostId = hostId,
                            caps = caps,
                            workspaceId = st.selectedWorkspaceId,
                            harness = st.selectedHarness,
                            mode = st.boardMode,
                            scope = st.boardScope,
                            cursor = cursor,
                        )
                    }
                    if (!isStillValid()) return@launch
                    batchPages++
                    val cleanNext = page.nextCursor?.takeIf { it.isNotBlank() && page.hasMore }
                    _homeState.update { cur ->
                        if (isAttentionScope) {
                            val existing = cur.attentionRows.mapTo(HashSet(cur.attentionRows.size)) { it.key }
                            val added = page.rows.filterNot { it.key in existing }
                            val merged = cur.attentionRows + added
                            attentionLoadedPages += 1
                            reachedTarget = anchor.anchorThreadId?.let { tid ->
                                merged.any { it.summary.threadId == tid }
                            } ?: (attentionLoadedPages >= anchor.loadedPages)
                            val hasServerTotal = page.attentionCount != null && !page.isLegacy
                            val exact = hasServerTotal || cur.attentionCountIsExact || cleanNext == null
                            val nextCount = when {
                                hasServerTotal -> page.attentionCount!!
                                cleanNext == null -> merged.size
                                !cur.attentionCountIsExact -> merged.size
                                else -> maxOf(cur.attentionThreadCount, merged.size)
                            }
                            cur.copy(
                                attentionRows = merged,
                                attentionNextCursor = cleanNext,
                                attentionHasMore = cleanNext != null,
                                attentionThreadCount = nextCount,
                                attentionCountIsExact = exact,
                            )
                        } else {
                            val existing = cur.indexRows.mapTo(HashSet(cur.indexRows.size)) { it.key }
                            val added = page.rows.filterNot { it.key in existing }
                            val merged = cur.indexRows + added
                            homeLoadedPages += 1
                            reachedTarget = anchor.anchorThreadId?.let { tid ->
                                merged.any { it.summary.threadId == tid }
                            } ?: (homeLoadedPages >= anchor.loadedPages)
                            val isMainUnfiltered = cur.boardMode == HomeBoardMode.MAIN &&
                                cur.boardScope == HomeBoardScope.ALL &&
                                cur.selectedHarness == null
                            cur.copy(
                                mainRows = if (isMainUnfiltered) merged else cur.mainRows,
                                mainHasMore = if (isMainUnfiltered) cleanNext != null else cur.mainHasMore,
                                indexRows = merged,
                                nextCursor = cleanNext,
                                hasMore = cleanNext != null,
                            )
                        }
                    }
                    cursor = cleanNext
                    if (reachedTarget) break
                }
                if (!isStillValid()) return@launch
                if (reachedTarget || cursor == null) {
                    // Target reached OR server confirmed end-of-list -> finalize restore!
                    pendingColdStartHomeAnchor = null
                    _homeState.update { cur ->
                        val rowsNow = if (isAttentionScope) cur.attentionRows else cur.indexRows
                        val emitNow = rowsNow.isNotEmpty()
                        cur.copy(
                            isRestoringAnchor = false,
                            pendingAnchorThreadId = if (emitNow) anchor.anchorThreadId else null,
                            pendingAnchorIndex = if (emitNow) anchor.firstVisibleIndex else null,
                            pendingAnchorOffset = if (emitNow) anchor.firstVisibleOffset else 0,
                            pendingAnchorIsBackgroundAdjust = false,
                        )
                    }
                    if (indexRefreshPendingAfterColdAnchor) {
                        indexRefreshPendingAfterColdAnchor = false
                        if (selectedHostId.value == hostId && _route.value is P4dRoute.Home) {
                            refreshThreadsOnly(preserveLoadedPages = true)
                        }
                    }
                } else {
                    // P2-R7-03: Hit single-batch budget while server still has more pages ->
                    // PRESERVE `pendingColdStartHomeAnchor` so "加载更多" / retry can finish restoring!
                    _homeState.update { it.copy(isRestoringAnchor = false) }
                    val loadedNow = if (isAttentionScope) attentionLoadedPages else homeLoadedPages
                    showToast("已加载 $loadedNow 页，继续加载更多可定位上次阅读位置", P4dToastKind.Information)
                }
            } catch (e: CancellationException) {
                throw e
            } catch (_: Throwable) {
                if (!isStillValid()) return@launch
                // P2-R7-03: Retryable failure -> PRESERVE `pendingColdStartHomeAnchor` (never consume early!)
                _homeState.update { it.copy(isRestoringAnchor = false) }
                showToast("深页位置恢复中断，可继续加载或下拉重试", P4dToastKind.Warning)
            }
        }
    }

    fun refreshThreadsOnly(preserveLoadedPages: Boolean = false) {
        val hostId = selectedHostId.value ?: return
        // P2-R6-02: Never let an index/thread refresh clobber a pending cold-start deep-page anchor!
        if (pendingColdStartHomeAnchor != null) {
            refreshHome(preserveLoadedPages = true)
            return
        }
        val snapshot = _homeState.value
        val caps = getCachedCapabilities(hostId, snapshot.selectedWorkspaceId)
        // P2-R9-02: If workspace metadata for this host was never committed yet, run full `refreshHome`!
        if (caps == null || workspacesLoadedForHostId != hostId) {
            refreshHome(preserveLoadedPages = preserveLoadedPages)
            return
        }
        coldAnchorContinuationJob?.cancel()
        coldAnchorContinuationJob = null
        homeRefreshJob?.cancel()
        homeLoadMoreJob?.cancel()
        attentionRefreshJob?.cancel()
        attentionLoadMoreJob?.cancel()
        val gen = homeRefreshCounter.incrementAndGet()
        val attnWs = if (snapshot.attentionAllWorkspaces) null else snapshot.selectedWorkspaceId
        val attnKey = AttentionQueryKey(hostId, attnWs)
        val attnGen = attentionRefreshCounter.incrementAndGet()
        attentionLoadMoreReqGen.incrementAndGet()
        val capEpoch = currentHostEpoch(hostId)
        val capAuthGen = RemoteFileTransfer.currentHostAuthGeneration(hostId)
        val capGen = currentHostCapGen(hostId)
        val startedConnected = hostStatuses.value[hostId]?.connected != false
        val startScrollGen = homeUserScrollGen.get()

        // P2-R7-04 / P2-R8-03 / P2-R9-04 / P2-R10-02: Refresh full loaded depth covering current
        // visible reading anchor without clamping >100 pages and without deep-scanning vanished rows!
        val targetPages = if (preserveLoadedPages) {
            homeLoadedPages.coerceAtLeast(1)
        } else {
            homeLoadedPages = 1
            1
        }
        val targetAttnPages = if (preserveLoadedPages) {
            attentionLoadedPages.coerceAtLeast(1)
        } else {
            attentionLoadedPages = 1
            1
        }
        val visibleReadingAnchor = if (preserveLoadedPages) {
            homeScrollAnchor.takeIf { a ->
                a.hostId == hostId &&
                    a.workspaceId == snapshot.selectedWorkspaceId &&
                    a.harness == snapshot.selectedHarness &&
                    a.boardMode == snapshot.boardMode &&
                    a.boardScope == snapshot.boardScope &&
                    a.attentionAllWorkspaces == snapshot.attentionAllWorkspaces &&
                    a.anchorThreadId != null
            }
        } else null
        val boardVisibleForBoundary = visibleReadingAnchor?.takeIf {
            it.boardScope != HomeBoardScope.ATTENTION
        }
        val boardTargetAnchorId = boardVisibleForBoundary?.anchorThreadId
        val boardAnchorUpdatedAtMs = boardVisibleForBoundary?.anchorUpdatedAtMs
        val attnVisibleForBoundary = visibleReadingAnchor?.takeIf {
            it.boardScope == HomeBoardScope.ATTENTION
        }
        val attnTargetAnchorId = attnVisibleForBoundary?.anchorThreadId

        // P2-R4-03: Mark `attentionIsLoading = true` while this joint refresh owns attention data!
        _homeState.update {
            it.copy(
                isRefreshing = true,
                isLoadingMore = false,
                attentionIsLoading = true,
                attentionIsLoadingMore = false,
                errorMessage = null,
            )
        }

        homeRefreshJob = viewModelScope.launch {
            runCatching {
                val preLiveStatus = PeerClient.hostConnectionStatus(hostId)
                if (!preLiveStatus.connected) {
                    throw IllegalStateException("主机当前未连接")
                }
                val capLiveEpoch = preLiveStatus.connectionEpoch
                val isStillActive = {
                    homeRefreshCounter.get() == gen &&
                        selectedHostId.value == hostId &&
                        currentHostCapGen(hostId) == capGen
                }
                val boardExtraPages = if (boardTargetAnchorId != null) MAX_ANCHOR_SHIFT_EXTRA_PAGES else 0
                val attnExtraPages = if (attnTargetAnchorId != null) MAX_ANCHOR_SHIFT_EXTRA_PAGES else 0
                val board = fetchBoardPagesMulti(
                    hostId = hostId,
                    caps = caps,
                    workspaceId = snapshot.selectedWorkspaceId,
                    harness = snapshot.selectedHarness,
                    mode = snapshot.boardMode,
                    scope = snapshot.boardScope,
                    pageCount = targetPages,
                    maxPagesBudget = targetPages + boardExtraPages,
                    targetAnchorThreadId = boardTargetAnchorId,
                    targetAnchorUpdatedAtMs = boardAnchorUpdatedAtMs,
                    maxExtraAnchorPages = boardExtraPages,
                    isStillValid = isStillActive,
                )
                val main = if (snapshot.boardMode == HomeBoardMode.MAIN && snapshot.boardScope == HomeBoardScope.ALL && snapshot.selectedHarness == null) {
                    board
                } else {
                    null
                }
                val attnResult = runCatching {
                    fetchAttentionPagesMulti(
                        hostId = hostId,
                        caps = caps,
                        workspaceId = attnWs,
                        pageCount = targetAttnPages,
                        maxPagesBudget = targetAttnPages + attnExtraPages,
                        targetAnchorThreadId = attnTargetAnchorId,
                        useSortBoundaryStop = attnTargetAnchorId != null,
                        maxExtraAnchorPages = attnExtraPages,
                        isStillValid = isStillActive,
                    )
                }
                val postLiveStatus = PeerClient.hostConnectionStatus(hostId)
                if (!postLiveStatus.connected || postLiveStatus.connectionEpoch != capLiveEpoch) {
                    throw IllegalStateException("主机连接已断开或已换代")
                }
                Triple(board, main, attnResult)
            }.onSuccess { (board, main, attnResult) ->
                if (homeRefreshCounter.get() != gen || selectedHostId.value != hostId) {
                    if (attentionRefreshCounter.get() == attnGen) {
                        _homeState.update { it.copy(attentionIsLoading = false, attentionIsLoadingMore = false) }
                    }
                    return@onSuccess
                }
                // P1-R5-02: Verify connection/epoch/capGen/authGen at final commit!
                val stillValidConn = currentHostEpoch(hostId) == capEpoch &&
                    currentHostCapGen(hostId) == capGen &&
                    RemoteFileTransfer.currentHostAuthGeneration(hostId) == capAuthGen &&
                    !(startedConnected && hostStatuses.value[hostId]?.connected == false)
                if (!stillValidConn) {
                    _homeState.update {
                        it.copy(
                            capabilities = null,
                            isRefreshing = false,
                            isLoadingMore = false,
                            attentionIsLoading = if (attentionRefreshCounter.get() == attnGen) false else it.attentionIsLoading,
                            attentionIsLoadingMore = if (attentionRefreshCounter.get() == attnGen) false else it.attentionIsLoadingMore,
                        )
                    }
                    return@onSuccess
                }

                val attn = attnResult.getOrNull()
                val attnErr = attnResult.exceptionOrNull()?.message
                val canWriteAttention = attentionRefreshCounter.get() == attnGen &&
                    currentAttentionQueryKey() == attnKey

                _homeState.update { st ->
                    // P2-R7-04: Install authoritative fresh prefix + `freshNextCursor` directly!
                    homeLoadedPages = board.fetchedPages

                    val attnUpdated = if (canWriteAttention) {
                        val freshAttnRows = if (attnErr == null && attn != null) attn.rows else emptyList()
                        val freshAttnCursor = if (attnErr == null && attn != null) attn.nextCursor else null
                        val freshAttnHasMore = freshAttnCursor != null
                        attentionLoadedPages = if (attnErr == null && attn != null) attn.fetchedPages else 1

                        val sameScopeAuthoritativeCount = if (attnKey.workspaceId == snapshot.selectedWorkspaceId) {
                            board.attentionCount
                        } else null
                        val resolvedCount = sameScopeAuthoritativeCount
                            ?: attn?.attentionCount?.takeIf { !attn.isLegacy }
                            ?: freshAttnRows.size
                        val exact = sameScopeAuthoritativeCount != null ||
                            (attn?.attentionCount != null && !attn.isLegacy) ||
                            (attnErr == null && !freshAttnHasMore)
                        st.copy(
                            attentionRows = freshAttnRows,
                            attentionNextCursor = freshAttnCursor,
                            attentionHasMore = freshAttnHasMore,
                            attentionError = attnErr,
                            attentionThreadCount = resolvedCount,
                            attentionCountIsExact = exact,
                            attentionIsLoading = false,
                            attentionIsLoadingMore = false,
                        )
                    } else st

                    // P2-R10-02 / P2-R10-03: Ordinary background refresh NEVER promotes a vanished row
                    // into cold-start recovery, and ONLY emits scroll compensation when the user has
                    // NOT scrolled during the refresh AND the primary visible row shifted index!
                    val activeVisible = visibleReadingAnchor?.takeIf { a ->
                        a.hostId == hostId &&
                            a.workspaceId == st.selectedWorkspaceId &&
                            a.harness == st.selectedHarness &&
                            a.boardMode == st.boardMode &&
                            a.boardScope == st.boardScope &&
                            a.attentionAllWorkspaces == st.attentionAllWorkspaces &&
                            (st.boardScope != HomeBoardScope.ATTENTION || canWriteAttention)
                    }
                    val isAttnScope = st.boardScope == HomeBoardScope.ATTENTION
                    val activeRows = if (isAttnScope) attnUpdated.attentionRows else board.rows
                    val prevRows = if (isAttnScope) st.attentionRows else st.indexRows
                    val userScrolledDuringRefresh = homeUserScrollGen.get() != startScrollGen
                    val visibleRowShifted = !userScrolledDuringRefresh &&
                        activeVisible?.anchorThreadId?.let { tid ->
                            val newIdx = activeRows.indexOfFirst { it.summary.threadId == tid }
                            val prevIdx = prevRows.indexOfFirst { it.summary.threadId == tid }
                            newIdx >= 0 && prevIdx >= 0 && newIdx != prevIdx
                        } == true
                    val emitShiftedAnchor = if (activeVisible != null &&
                        !(isAttnScope && attnErr != null) &&
                        visibleRowShifted
                    ) activeVisible else null

                    // P2-R11-02 / P2-R12-03: Preserve genuine cold-start pending targets AND
                    // preserve an unconsumed background adjustment target while the user remains
                    // stationary (`!userScrolledDuringRefresh`), scope matches, and the target
                    // thread still exists in `activeRows`; revoke immediately if user scrolled,
                    // scope changed, or the target vanished!
                    val keepColdPending = !userScrolledDuringRefresh && !st.pendingAnchorIsBackgroundAdjust
                    val keepValidBgPending = !userScrolledDuringRefresh &&
                        st.pendingAnchorIsBackgroundAdjust &&
                        st.pendingAnchorThreadId != null &&
                        !(isAttnScope && attnErr != null) &&
                        activeRows.any { it.summary.threadId == st.pendingAnchorThreadId }
                    val keepExistingPending = keepColdPending || keepValidBgPending
                    val nextPendingThreadId = emitShiftedAnchor?.anchorThreadId
                        ?: if (keepExistingPending) st.pendingAnchorThreadId else null
                    val nextPendingIndex = emitShiftedAnchor?.firstVisibleIndex
                        ?: if (keepExistingPending) st.pendingAnchorIndex else null
                    val nextPendingOffset = when {
                        emitShiftedAnchor != null -> emitShiftedAnchor.firstVisibleOffset
                        keepExistingPending -> st.pendingAnchorOffset
                        else -> 0
                    }
                    val nextPendingIsBg = emitShiftedAnchor != null || keepValidBgPending

                    attnUpdated.copy(
                        mainRows = if (main != null) board.rows else st.mainRows,
                        mainHasMore = if (main != null) board.hasMore else st.mainHasMore,
                        indexRows = board.rows,
                        nextCursor = board.nextCursor,
                        hasMore = board.hasMore,
                        unclassifiedCount = board.unclassifiedCount ?: st.unclassifiedCount,
                        automationCount = board.automationCount ?: st.automationCount,
                        isLegacyHost = board.isLegacy,
                        isRefreshing = false,
                        isLoadingMore = false,
                        pendingAnchorThreadId = nextPendingThreadId,
                        pendingAnchorIndex = nextPendingIndex,
                        pendingAnchorOffset = nextPendingOffset,
                        pendingAnchorIsBackgroundAdjust = nextPendingIsBg,
                        errorMessage = null,
                    )
                }
            }.onFailure { err ->
                if (homeRefreshCounter.get() != gen || selectedHostId.value != hostId) {
                    if (attentionRefreshCounter.get() == attnGen) {
                        _homeState.update { it.copy(attentionIsLoading = false, attentionIsLoadingMore = false) }
                    }
                    return@onFailure
                }
                _homeState.update {
                    it.copy(
                        isRefreshing = false,
                        isLoadingMore = false,
                        attentionIsLoading = if (attentionRefreshCounter.get() == attnGen) false else it.attentionIsLoading,
                        attentionIsLoadingMore = if (attentionRefreshCounter.get() == attnGen) false else it.attentionIsLoadingMore,
                        errorMessage = err.message,
                    )
                }
            }
        }
    }

    private suspend fun fetchBoardPagesMulti(
        hostId: String,
        caps: RemoteCapabilities,
        workspaceId: String?,
        harness: String?,
        mode: HomeBoardMode,
        scope: HomeBoardScope,
        pageCount: Int,
        maxPagesBudget: Int = MAX_PRESERVE_REFRESH_PAGES,
        targetAnchorThreadId: String? = null,
        targetAnchorUpdatedAtMs: Long? = null,
        maxExtraAnchorPages: Int = 0,
        isStillValid: () -> Boolean = { true },
    ): BoardPageFetchResult {
        var cursor: String? = null
        val rows = mutableListOf<RemoteThreadIndexRow>()
        val seen = HashSet<ThreadKey>()
        var last: BoardPageFetchResult? = null
        var firstMeta: BoardPageFetchResult? = null
        var fetchedPages = 0
        val budget = maxPagesBudget.coerceAtLeast(1)
        val minPages = pageCount.coerceIn(1, budget)
        val maxPages = (minPages + maxExtraAnchorPages.coerceAtLeast(0)).coerceAtMost(budget)
        var foundPrimary = targetAnchorThreadId.isNullOrBlank()
        var passedSortBoundary = false
        for (i in 0 until maxPages) {
            if (i > 0 && !isStillValid()) break
            if (i > 0 && i % MAX_DEEP_REFRESH_PAGES == 0) kotlinx.coroutines.yield()
            val page = fetchBoardPage(hostId, caps, workspaceId, harness, mode, scope, cursor)
            if (firstMeta == null) firstMeta = page
            last = page
            fetchedPages++
            for (r in page.rows) {
                if (seen.add(r.key)) {
                    rows.add(r)
                    val tid = r.summary.threadId
                    if (!foundPrimary && tid == targetAnchorThreadId) {
                        foundPrimary = true
                    }
                    // P2-R12-02: Server orders main/all by `(updated_at_ms DESC, id ASC)` and
                    // thread `updated_at_ms` is monotonic non-decreasing: once a row is strictly
                    // past `(targetAnchorUpdatedAtMs, targetAnchorThreadId)`, target cannot exist
                    // on any later page (completely immune to neighbor activity reorderings!).
                    if (!page.isLegacy &&
                        !foundPrimary &&
                        !passedSortBoundary &&
                        !targetAnchorThreadId.isNullOrBlank() &&
                        targetAnchorUpdatedAtMs != null &&
                        targetAnchorUpdatedAtMs > 0L
                    ) {
                        val ts = r.summary.updatedAtMs
                        if (ts < targetAnchorUpdatedAtMs ||
                            (ts == targetAnchorUpdatedAtMs && tid > targetAnchorThreadId)
                        ) {
                            passedSortBoundary = true
                        }
                    }
                }
            }
            val cleanNext = page.nextCursor?.takeIf { it.isNotBlank() && page.hasMore }
            if (cleanNext == null) break
            cursor = cleanNext
            if (i + 1 >= minPages && (foundPrimary || passedSortBoundary)) break
        }
        val meta = firstMeta!!
        val tail = last!!
        val cleanTailCursor = tail.nextCursor?.takeIf { it.isNotBlank() && tail.hasMore }
        return BoardPageFetchResult(
            rows = rows,
            attentionCount = meta.attentionCount,
            unclassifiedCount = meta.unclassifiedCount,
            automationCount = meta.automationCount,
            nextCursor = cleanTailCursor,
            hasMore = cleanTailCursor != null,
            isLegacy = tail.isLegacy,
            fetchedPages = fetchedPages.coerceAtLeast(1),
        )
    }

    private suspend fun fetchAttentionPagesMulti(
        hostId: String,
        caps: RemoteCapabilities,
        workspaceId: String?,
        pageCount: Int,
        maxPagesBudget: Int = MAX_PRESERVE_REFRESH_PAGES,
        targetAnchorThreadId: String? = null,
        useSortBoundaryStop: Boolean = false,
        maxExtraAnchorPages: Int = 0,
        isStillValid: () -> Boolean = { true },
    ): BoardPageFetchResult {
        var cursor: String? = null
        val rows = mutableListOf<RemoteThreadIndexRow>()
        val seen = HashSet<ThreadKey>()
        var last: BoardPageFetchResult? = null
        var firstMeta: BoardPageFetchResult? = null
        var fetchedPages = 0
        val budget = maxPagesBudget.coerceAtLeast(1)
        val minPages = pageCount.coerceIn(1, budget)
        val maxPages = (minPages + maxExtraAnchorPages.coerceAtLeast(0)).coerceAtMost(budget)
        var foundPrimary = targetAnchorThreadId.isNullOrBlank()
        var passedSortBoundary = false
        for (i in 0 until maxPages) {
            if (i > 0 && !isStillValid()) break
            if (i > 0 && i % MAX_DEEP_REFRESH_PAGES == 0) kotlinx.coroutines.yield()
            val page = fetchAttentionPage(hostId, caps, workspaceId, cursor)
            if (firstMeta == null) firstMeta = page
            last = page
            fetchedPages++
            for (r in page.rows) {
                if (seen.add(r.key)) {
                    rows.add(r)
                    val tid = r.summary.threadId
                    if (!foundPrimary && tid == targetAnchorThreadId) {
                        foundPrimary = true
                    }
                    // P2-R12-02: Server orders `attention` deterministically by `id ASC`:
                    // once `tid > targetAnchorThreadId`, target cannot appear on any later page!
                    if (useSortBoundaryStop &&
                        !page.isLegacy &&
                        !foundPrimary &&
                        !passedSortBoundary &&
                        !targetAnchorThreadId.isNullOrBlank() &&
                        tid > targetAnchorThreadId
                    ) {
                        passedSortBoundary = true
                    }
                }
            }
            val cleanNext = page.nextCursor?.takeIf { it.isNotBlank() && page.hasMore }
            if (cleanNext == null) break
            cursor = cleanNext
            if (i + 1 >= minPages && (foundPrimary || passedSortBoundary)) break
        }
        val meta = firstMeta!!
        val tail = last!!
        val cleanTailCursor = tail.nextCursor?.takeIf { it.isNotBlank() && tail.hasMore }
        return BoardPageFetchResult(
            rows = rows,
            attentionCount = meta.attentionCount,
            unclassifiedCount = meta.unclassifiedCount,
            automationCount = meta.automationCount,
            nextCursor = cleanTailCursor,
            hasMore = cleanTailCursor != null,
            isLegacy = tail.isLegacy,
            fetchedPages = fetchedPages.coerceAtLeast(1),
        )
    }

    fun loadMoreHomeThreads() {
        val hostId = selectedHostId.value ?: return
        val snapshot = _homeState.value
        val caps = getCachedCapabilities(hostId, snapshot.selectedWorkspaceId) ?: return
        val cursor = snapshot.nextCursor ?: return
        // P2-R7-02: Mutually exclude manual load-more while cold-start continuation owns cursor!
        if (!snapshot.hasMore || snapshot.isLoadingMore || snapshot.isRefreshing || snapshot.isRestoringAnchor) return

        val expectedKey = HomeQueryKey(
            hostId = hostId,
            workspaceId = snapshot.selectedWorkspaceId,
            harness = snapshot.selectedHarness,
            mode = snapshot.boardMode,
            scope = snapshot.boardScope,
        )
        val gen = homeRefreshCounter.get()
        val startCapGen = currentHostCapGen(hostId)
        homeLoadMoreJob?.cancel()
        _homeState.update { it.copy(isLoadingMore = true) }

        homeLoadMoreJob = viewModelScope.launch {
            runCatching {
                fetchBoardPage(
                    hostId = hostId,
                    caps = caps,
                    workspaceId = snapshot.selectedWorkspaceId,
                    harness = snapshot.selectedHarness,
                    mode = snapshot.boardMode,
                    scope = snapshot.boardScope,
                    cursor = cursor,
                )
            }.onSuccess { pageData ->
                val cur = _homeState.value
                val curKey = HomeQueryKey(
                    hostId = selectedHostId.value.orEmpty(),
                    workspaceId = cur.selectedWorkspaceId,
                    harness = cur.selectedHarness,
                    mode = cur.boardMode,
                    scope = cur.boardScope,
                )
                if (homeRefreshCounter.get() != gen) return@onSuccess
                if (currentHostCapGen(hostId) != startCapGen || curKey != expectedKey) {
                    _homeState.update { it.copy(isLoadingMore = false) }
                    return@onSuccess
                }
                val cleanNext = pageData.nextCursor?.takeIf { it.isNotBlank() && pageData.hasMore }
                homeLoadedPages += 1
                var anchorCompleted = false
                _homeState.update { st ->
                    val existingKeys = st.indexRows.map { it.key }.toSet()
                    val added = pageData.rows.filterNot { it.key in existingKeys }
                    val merged = st.indexRows + added
                    val isMainUnfiltered = st.boardMode == HomeBoardMode.MAIN &&
                        st.boardScope == HomeBoardScope.ALL &&
                        st.selectedHarness == null
                    // P2-R7-03: If a paused cold-start deep anchor matches this scope and is now
                    // reached (or server reached end-of-list), complete the jump cleanly!
                    val pausedAnchor = pendingColdStartHomeAnchor?.takeIf { a ->
                        a.hostId == hostId &&
                            a.workspaceId == st.selectedWorkspaceId &&
                            a.harness == st.selectedHarness &&
                            a.boardMode == st.boardMode &&
                            a.boardScope == st.boardScope &&
                            a.boardScope != HomeBoardScope.ATTENTION
                    }
                    val anchorHit = pausedAnchor != null && (
                        pausedAnchor.anchorThreadId?.let { tid -> merged.any { it.summary.threadId == tid } } == true ||
                            cleanNext == null
                        )
                    if (anchorHit) anchorCompleted = true
                    st.copy(
                        mainRows = if (isMainUnfiltered) merged else st.mainRows,
                        mainHasMore = if (isMainUnfiltered) cleanNext != null else st.mainHasMore,
                        indexRows = merged,
                        nextCursor = cleanNext,
                        hasMore = cleanNext != null,
                        isLoadingMore = false,
                        pendingAnchorThreadId = if (anchorHit) pausedAnchor!!.anchorThreadId else st.pendingAnchorThreadId,
                        pendingAnchorIndex = if (anchorHit) pausedAnchor!!.firstVisibleIndex else st.pendingAnchorIndex,
                        pendingAnchorOffset = if (anchorHit) pausedAnchor!!.firstVisibleOffset else st.pendingAnchorOffset,
                        pendingAnchorIsBackgroundAdjust = if (anchorHit) false else st.pendingAnchorIsBackgroundAdjust,
                    )
                }
                if (anchorCompleted) {
                    pendingColdStartHomeAnchor = null
                    if (indexRefreshPendingAfterColdAnchor) {
                        indexRefreshPendingAfterColdAnchor = false
                        if (selectedHostId.value == hostId && _route.value is P4dRoute.Home) {
                            refreshThreadsOnly(preserveLoadedPages = true)
                        }
                    }
                }
            }.onFailure { err ->
                if (homeRefreshCounter.get() != gen || selectedHostId.value != hostId) return@onFailure
                _homeState.update { it.copy(isLoadingMore = false, errorMessage = err.message) }
            }
        }
    }

    fun refreshAttentionList() {
        val hostId = selectedHostId.value ?: return
        val snapshot = _homeState.value
        // P2-R8-02: If a paused cold-start anchor STILL matches this exact Attention scope (e.g. user
        // pulled-to-refresh after a retryable continuation error), preserve & retry via `refreshHome`!
        val matchingPausedAttnAnchor = pendingColdStartHomeAnchor?.takeIf { a ->
            a.hostId == hostId &&
                a.boardScope == HomeBoardScope.ATTENTION &&
                snapshot.boardScope == HomeBoardScope.ATTENTION &&
                a.attentionAllWorkspaces == snapshot.attentionAllWorkspaces &&
                (a.attentionAllWorkspaces || a.workspaceId == snapshot.selectedWorkspaceId)
        }
        if (matchingPausedAttnAnchor != null) {
            refreshHome(preserveLoadedPages = false)
            return
        }
        val caps = getCachedCapabilities(hostId, snapshot.selectedWorkspaceId)
        // P2-R9-02: If capabilities OR workspace metadata for this host haven't been loaded yet, run full `refreshHome`!
        if (caps == null || workspacesLoadedForHostId != hostId) {
            refreshHome()
            return
        }
        val wsId = if (snapshot.attentionAllWorkspaces) null else snapshot.selectedWorkspaceId
        val expectedKey = AttentionQueryKey(hostId, wsId)
        val startCapGen = currentHostCapGen(hostId)
        coldAnchorContinuationJob?.cancel()
        coldAnchorContinuationJob = null
        indexRefreshPendingAfterColdAnchor = false
        attentionRefreshJob?.cancel()
        attentionLoadMoreJob?.cancel()
        val gen = attentionRefreshCounter.incrementAndGet()
        attentionLoadMoreReqGen.incrementAndGet()
        attentionLoadedPages = 1
        pendingColdStartHomeAnchor = null
        // P1-R3-07: Immediately reset attentionIsLoadingMore so cancelled load-more never deadlocks pagination!
        _homeState.update {
            it.copy(
                attentionIsLoading = true,
                attentionIsLoadingMore = false,
                attentionError = null,
                isRestoringAnchor = false,
                pendingAnchorThreadId = null,
                pendingAnchorIndex = null,
            )
        }

        attentionRefreshJob = viewModelScope.launch {
            runCatching {
                fetchAttentionPage(hostId, caps, wsId, cursor = null)
            }.onSuccess { page ->
                if (attentionRefreshCounter.get() != gen) return@onSuccess
                if (currentHostCapGen(hostId) != startCapGen || currentAttentionQueryKey() != expectedKey) {
                    // P2-R6-04: Query identity changed while we still owned `gen` -> never strand loading!
                    _homeState.update { it.copy(attentionIsLoading = false, attentionIsLoadingMore = false) }
                    return@onSuccess
                }
                val cleanNext = page.nextCursor?.takeIf { it.isNotBlank() && page.hasMore }
                attentionLoadedPages = 1
                _homeState.update { st ->
                    // P1-R2-05: Never overwrite exact total with partial 50-row count when `hasMore == true`!
                    val resolvedCount = page.attentionCount ?: page.rows.size
                    val exact = page.attentionCount != null || cleanNext == null
                    st.copy(
                        attentionRows = page.rows,
                        attentionNextCursor = cleanNext,
                        attentionHasMore = cleanNext != null,
                        attentionThreadCount = resolvedCount,
                        attentionCountIsExact = exact,
                        attentionIsLoading = false,
                        attentionIsLoadingMore = false,
                        attentionError = null,
                    )
                }
            }.onFailure { err ->
                if (attentionRefreshCounter.get() != gen) return@onFailure
                if (currentAttentionQueryKey() != expectedKey) {
                    _homeState.update { it.copy(attentionIsLoading = false, attentionIsLoadingMore = false) }
                    return@onFailure
                }
                _homeState.update {
                    it.copy(
                        attentionRows = emptyList(),
                        attentionNextCursor = null,
                        attentionHasMore = false,
                        attentionIsLoading = false,
                        attentionIsLoadingMore = false,
                        attentionError = err.message ?: "加载待处理会话失败",
                    )
                }
            }
        }
    }

    fun loadMoreAttentionThreads() {
        val hostId = selectedHostId.value ?: return
        val snapshot = _homeState.value
        val caps = getCachedCapabilities(hostId, snapshot.selectedWorkspaceId) ?: return
        val cursor = snapshot.attentionNextCursor ?: return
        // P2-R4-03 / P2-R7-02: Block manual load-more while joint refresh or cold-start continuation owns cursor!
        if (!snapshot.attentionHasMore ||
            snapshot.attentionIsLoadingMore ||
            snapshot.attentionIsLoading ||
            snapshot.isRefreshing ||
            snapshot.isRestoringAnchor
        ) return
        val wsId = if (snapshot.attentionAllWorkspaces) null else snapshot.selectedWorkspaceId
        val expectedKey = AttentionQueryKey(hostId, wsId)
        val gen = attentionRefreshCounter.get()
        val loadMoreGen = attentionLoadMoreReqGen.incrementAndGet()
        val startCapGen = currentHostCapGen(hostId)
        attentionLoadMoreJob?.cancel()
        _homeState.update { it.copy(attentionIsLoadingMore = true) }

        attentionLoadMoreJob = viewModelScope.launch {
            runCatching {
                fetchAttentionPage(hostId, caps, wsId, cursor = cursor)
            }.onSuccess { page ->
                if (attentionRefreshCounter.get() != gen || attentionLoadMoreReqGen.get() != loadMoreGen) {
                    return@onSuccess
                }
                if (currentHostCapGen(hostId) != startCapGen ||
                    currentAttentionQueryKey() != expectedKey ||
                    _homeState.value.attentionNextCursor != cursor
                ) {
                    // P2-R7-02: Release owned `attentionIsLoadingMore` flag before exiting!
                    _homeState.update { it.copy(attentionIsLoadingMore = false) }
                    return@onSuccess
                }
                val cleanNext = page.nextCursor?.takeIf { it.isNotBlank() && page.hasMore }
                attentionLoadedPages += 1
                var anchorCompleted = false
                _homeState.update { st ->
                    val existing = st.attentionRows.map { it.key }.toSet()
                    val added = page.rows.filterNot { it.key in existing }
                    val merged = st.attentionRows + added
                    // P2-R3-04: On legacy hosts, last batch NEVER overwrites total with partial batch size;
                    // use full deduplicated `merged.size` once `hasMore == false`!
                    val hasServerAuthoritativeTotal = page.attentionCount != null && !page.isLegacy
                    val exact = hasServerAuthoritativeTotal || st.attentionCountIsExact || cleanNext == null
                    val nextCount = when {
                        hasServerAuthoritativeTotal -> page.attentionCount!!
                        cleanNext == null -> merged.size
                        !st.attentionCountIsExact -> merged.size
                        else -> maxOf(st.attentionThreadCount, merged.size)
                    }
                    // P2-R7-03: Complete paused cold-start attention anchor if reached or at end-of-list!
                    val pausedAnchor = pendingColdStartHomeAnchor?.takeIf { a ->
                        a.hostId == hostId &&
                            a.boardScope == HomeBoardScope.ATTENTION &&
                            st.boardScope == HomeBoardScope.ATTENTION &&
                            a.attentionAllWorkspaces == st.attentionAllWorkspaces &&
                            (a.attentionAllWorkspaces || a.workspaceId == st.selectedWorkspaceId)
                    }
                    val anchorHit = pausedAnchor != null && (
                        pausedAnchor.anchorThreadId?.let { tid -> merged.any { it.summary.threadId == tid } } == true ||
                            cleanNext == null
                        )
                    if (anchorHit) anchorCompleted = true
                    st.copy(
                        attentionRows = merged,
                        attentionNextCursor = cleanNext,
                        attentionHasMore = cleanNext != null,
                        attentionThreadCount = nextCount,
                        attentionCountIsExact = exact,
                        attentionIsLoadingMore = false,
                        pendingAnchorThreadId = if (anchorHit) pausedAnchor!!.anchorThreadId else st.pendingAnchorThreadId,
                        pendingAnchorIndex = if (anchorHit) pausedAnchor!!.firstVisibleIndex else st.pendingAnchorIndex,
                        pendingAnchorOffset = if (anchorHit) pausedAnchor!!.firstVisibleOffset else st.pendingAnchorOffset,
                        pendingAnchorIsBackgroundAdjust = if (anchorHit) false else st.pendingAnchorIsBackgroundAdjust,
                    )
                }
                if (anchorCompleted) {
                    pendingColdStartHomeAnchor = null
                    if (indexRefreshPendingAfterColdAnchor) {
                        indexRefreshPendingAfterColdAnchor = false
                        if (selectedHostId.value == hostId && _route.value is P4dRoute.Home) {
                            refreshThreadsOnly(preserveLoadedPages = true)
                        }
                    }
                }
            }.onFailure { err ->
                if (attentionRefreshCounter.get() != gen || attentionLoadMoreReqGen.get() != loadMoreGen) {
                    return@onFailure
                }
                if (currentAttentionQueryKey() != expectedKey) {
                    _homeState.update { it.copy(attentionIsLoadingMore = false) }
                    return@onFailure
                }
                _homeState.update {
                    it.copy(attentionIsLoadingMore = false, attentionError = err.message ?: "加载更多待处理失败")
                }
            }
        }
    }

    private data class HomeQueryKey(
        val hostId: String,
        val workspaceId: String?,
        val harness: String?,
        val mode: HomeBoardMode,
        val scope: HomeBoardScope,
    )

    private data class HomeRefreshBundle(
        val workspaces: List<RemoteSharedWorkspaceInfo>,
        val selectedWorkspaceId: String?,
        val queryHarness: String?,
        val queryMode: HomeBoardMode,
        val queryScope: HomeBoardScope,
        val caps: RemoteCapabilities?,
        val capsError: String?,
        val capLiveEpoch: Long,
        val capEpoch: Long,
        val capAuthGen: Long,
        val capGen: Long,
        val startedConnected: Boolean,
        val mainPage: BoardPageFetchResult?,
        val boardPage: BoardPageFetchResult?,
        val attentionKey: AttentionQueryKey,
        val attentionPage: BoardPageFetchResult?,
        val attentionErr: String?,
        val appliedColdAnchor: HomeScrollAnchor?,
        val visibleReadingAnchor: HomeScrollAnchor?,
    )

    private data class BoardPageFetchResult(
        val rows: List<RemoteThreadIndexRow>,
        val attentionCount: Int?,
        val unclassifiedCount: Int?,
        val automationCount: Int?,
        val nextCursor: String?,
        val hasMore: Boolean,
        val isLegacy: Boolean,
        val fetchedPages: Int = 1,
    )

    private suspend fun fetchBoardPage(
        hostId: String,
        caps: RemoteCapabilities,
        workspaceId: String?,
        harness: String?,
        mode: HomeBoardMode,
        scope: HomeBoardScope,
        cursor: String?,
    ): BoardPageFetchResult {
        if (caps.supportsThreadIndex) {
            try {
                val (view, originGroup) = when (mode) {
                    HomeBoardMode.MAIN -> ThreadIndexView.MAIN to null
                    HomeBoardMode.ALL -> ThreadIndexView.ALL to null
                    HomeBoardMode.AUTOMATION -> ThreadIndexView.ALL to ThreadOriginGroup.AUTOMATION
                    HomeBoardMode.UNCLASSIFIED -> ThreadIndexView.ALL to ThreadOriginGroup.UNCLASSIFIED
                    HomeBoardMode.DELEGATED -> ThreadIndexView.ALL to ThreadOriginGroup.DELEGATED
                }
                val statusFilter = if (scope == HomeBoardScope.RUNNING) ThreadStatusFilter.RUNNING else null
                val res = PeerClient.listThreadIndex(
                    hostId = hostId,
                    view = view,
                    sharedWorkspaceId = workspaceId,
                    originGroup = originGroup,
                    status = statusFilter,
                    harness = harness,
                    cursor = cursor,
                    limit = 50,
                )
                return BoardPageFetchResult(
                    rows = res.rows,
                    attentionCount = res.attentionThreadCount,
                    unclassifiedCount = res.unclassifiedCount,
                    automationCount = res.automationCount,
                    nextCursor = res.nextCursor,
                    hasMore = res.hasMore && !res.nextCursor.isNullOrBlank(),
                    isLegacy = false,
                )
            } catch (err: PeerBridgeException) {
                if (err.code != "unknown_method") throw err
            }
        }

        return fetchLegacyFilteredBoardPage(
            hostId = hostId,
            workspaceId = workspaceId,
            harness = harness,
            mode = mode,
            scope = scope,
            startCursor = cursor,
        )
    }

    private suspend fun fetchAttentionPage(
        hostId: String,
        caps: RemoteCapabilities,
        workspaceId: String?,
        cursor: String?,
    ): BoardPageFetchResult {
        if (caps.supportsThreadIndex) {
            try {
                val res = PeerClient.listThreadIndex(
                    hostId = hostId,
                    view = ThreadIndexView.ATTENTION,
                    sharedWorkspaceId = workspaceId,
                    cursor = cursor,
                    limit = 50,
                )
                return BoardPageFetchResult(
                    rows = res.rows,
                    attentionCount = res.attentionThreadCount,
                    unclassifiedCount = res.unclassifiedCount,
                    automationCount = res.automationCount,
                    nextCursor = res.nextCursor,
                    hasMore = res.hasMore && !res.nextCursor.isNullOrBlank(),
                    isLegacy = false,
                )
            } catch (err: PeerBridgeException) {
                if (err.code != "unknown_method") throw err
            }
        }

        return fetchLegacyFilteredBoardPage(
            hostId = hostId,
            workspaceId = workspaceId,
            harness = null,
            mode = HomeBoardMode.ALL,
            scope = HomeBoardScope.ATTENTION,
            startCursor = cursor,
        )
    }

    private suspend fun fetchLegacyFilteredBoardPage(
        hostId: String,
        workspaceId: String?,
        harness: String?,
        mode: HomeBoardMode,
        scope: HomeBoardScope,
        startCursor: String?,
    ): BoardPageFetchResult {
        val collected = mutableListOf<RemoteThreadIndexRow>()
        val seenKeys = HashSet<ThreadKey>()
        var nextCursor = startCursor
        var hasMore = true

        for (pageIdx in 0 until MAX_LEGACY_FILL_PAGES) {
            val legacy = PeerClient.listThreads(
                hostId = hostId,
                sharedWorkspaceId = workspaceId,
                cursor = nextCursor,
                limit = 50,
            )
            val allDistinct = legacy.threads.distinctBy { it.key }
            val childrenByParentId = allDistinct
                .filter { !it.parentThreadId.isNullOrBlank() }
                .groupBy { it.parentThreadId!! }

            val mapped = allDistinct.map { summary ->
                val knownKids = childrenByParentId[summary.threadId].orEmpty()
                val rollup = legacy.threadRollups[summary.threadId]
                RemoteThreadIndexRow(
                    summary = summary,
                    creationOrigin = rollup?.creationOrigin ?: "unknown",
                    isDelegated = rollup?.isDelegated ?: summary.isMarkedDelegated,
                    directChildCount = rollup?.directChildCount ?: knownKids.size.takeIf { it > 0 },
                    childCount = rollup?.childCount ?: knownKids.size.takeIf { it > 0 },
                    runningChildCount = rollup?.runningChildCount
                        ?: knownKids.count { it.state.isRunning }.takeIf { knownKids.isNotEmpty() },
                    attentionChildCount = rollup?.attentionChildCount
                        ?: knownKids.count { it.selfNeedsAttention }.takeIf { knownKids.isNotEmpty() },
                    automationRunCount = rollup?.automationRunCount ?: 0,
                )
            }

            val filtered = mapped.filter { row ->
                val modeMatch = when (mode) {
                    HomeBoardMode.MAIN -> !row.isDelegated
                    HomeBoardMode.DELEGATED -> row.isDelegated
                    HomeBoardMode.ALL, HomeBoardMode.AUTOMATION, HomeBoardMode.UNCLASSIFIED -> true
                }
                val harnessMatch = harness.isNullOrBlank() || row.summary.harness.equals(harness, ignoreCase = true)
                val scopeMatch = when (scope) {
                    HomeBoardScope.ALL -> true
                    HomeBoardScope.RUNNING -> row.hasAnyRunning
                    // P1-R2-11: Legacy ATTENTION strictly includes threads that themselves need attention!
                    HomeBoardScope.ATTENTION -> row.selfNeedsAttention
                }
                modeMatch && harnessMatch && scopeMatch
            }

            for (row in filtered) {
                if (seenKeys.add(row.key)) {
                    collected.add(row)
                }
            }

            nextCursor = legacy.nextCursor
            hasMore = legacy.hasMore && !nextCursor.isNullOrBlank()
            if (!hasMore || collected.size >= LEGACY_TARGET_PAGE_FILL) break
        }

        return BoardPageFetchResult(
            rows = collected,
            // P2-R3-04: Only treat first-page complete scan as full total; paginated legacy tail returns null
            // so caller uses the full deduplicated merged count across all pages!
            attentionCount = if (scope == HomeBoardScope.ATTENTION && !hasMore && startCursor == null) collected.size else null,
            unclassifiedCount = 0,
            automationCount = 0,
            nextCursor = if (hasMore) nextCursor else null,
            hasMore = hasMore,
            isLegacy = true,
        )
    }

    // -----------------------------------------------------------------------
    // Isolated Search with Legacy Multi-Page Fill (`P1-R2-11`)
    // -----------------------------------------------------------------------

    fun updateSearchQuery(query: String) {
        _searchState.update { it.copy(query = query, nextCursor = null, hasMore = false) }
        scheduleSearch()
    }

    fun updateSearchFilters(
        harness: String? = _searchState.value.selectedHarness,
        workspaceId: String? = _searchState.value.selectedWorkspaceId,
    ) {
        _searchState.update {
            it.copy(
                selectedHarness = harness,
                selectedWorkspaceId = workspaceId,
                nextCursor = null,
                hasMore = false,
            )
        }
        scheduleSearch()
    }

    fun clearSearchFilters() {
        searchDebounceJob?.cancel()
        searchLoadMoreJob?.cancel()
        searchRefreshCounter.incrementAndGet()
        _searchState.value = SearchUiState()
    }

    private fun scheduleSearch() {
        searchDebounceJob?.cancel()
        searchLoadMoreJob?.cancel()
        val st = _searchState.value
        val phrase = st.query.trim()
        if (phrase.isEmpty() && st.selectedHarness == null && st.selectedWorkspaceId == null) {
            searchRefreshCounter.incrementAndGet()
            _searchState.update {
                it.copy(
                    results = emptyList(),
                    nextCursor = null,
                    hasMore = false,
                    isSearching = false,
                    isLoadingMore = false,
                    errorMessage = null,
                )
            }
            return
        }
        searchDebounceJob = viewModelScope.launch {
            delay(300L)
            executeSearch(cursor = null)
        }
    }

    fun loadMoreSearch() {
        val st = _searchState.value
        val cursor = st.nextCursor ?: return
        if (!st.hasMore || st.isSearching || st.isLoadingMore) return
        searchLoadMoreJob?.cancel()
        searchLoadMoreJob = viewModelScope.launch {
            executeSearch(cursor = cursor)
        }
    }

    private suspend fun executeSearch(cursor: String?) {
        val hostId = selectedHostId.value ?: return
        val st = _searchState.value
        val phrase = st.query.trim()
        val harness = st.selectedHarness
        val workspaceId = st.selectedWorkspaceId
        val gen = if (cursor == null) searchRefreshCounter.incrementAndGet() else searchRefreshCounter.get()

        if (cursor == null) {
            _searchState.update { it.copy(isSearching = true, isLoadingMore = false, errorMessage = null) }
        } else {
            _searchState.update { it.copy(isLoadingMore = true, errorMessage = null) }
        }

        val caps = getHostProtocolCapabilities(hostId)
        runCatching {
            if (caps?.supportsThreadIndex == true) {
                val res = PeerClient.listThreadIndex(
                    hostId = hostId,
                    view = ThreadIndexView.ALL,
                    sharedWorkspaceId = workspaceId,
                    search = phrase.takeIf { it.isNotEmpty() },
                    harness = harness,
                    cursor = cursor,
                    limit = 50,
                )
                Triple(res.rows, res.nextCursor, res.hasMore && !res.nextCursor.isNullOrBlank())
            } else {
                // P1-R2-11: Loop legacy search pages when harness client-filter yields sparse/empty first page!
                val collected = mutableListOf<RemoteThreadIndexRow>()
                val seen = HashSet<ThreadKey>()
                var nextCur = cursor
                var more = true
                for (p in 0 until MAX_LEGACY_FILL_PAGES) {
                    val legacy = PeerClient.listThreads(
                        hostId = hostId,
                        sharedWorkspaceId = workspaceId,
                        search = phrase.takeIf { it.isNotEmpty() },
                        cursor = nextCur,
                        limit = 50,
                    )
                    val matched = legacy.threads
                        .filter { harness == null || it.harness.equals(harness, ignoreCase = true) }
                        .map { RemoteThreadIndexRow(summary = it, isDelegated = it.isMarkedDelegated) }
                    for (r in matched) {
                        if (seen.add(r.key)) collected.add(r)
                    }
                    nextCur = legacy.nextCursor
                    more = legacy.hasMore && !nextCur.isNullOrBlank()
                    if (!more || collected.size >= LEGACY_TARGET_PAGE_FILL || harness == null) break
                }
                Triple(collected, if (more) nextCur else null, more)
            }
        }.onSuccess { (rows, nextCursor, hasMore) ->
            val cur = _searchState.value
            if (searchRefreshCounter.get() != gen ||
                selectedHostId.value != hostId ||
                cur.query.trim() != phrase ||
                cur.selectedHarness != harness ||
                cur.selectedWorkspaceId != workspaceId
            ) {
                return@onSuccess
            }
            _searchState.update { s ->
                val merged = if (cursor == null) {
                    rows
                } else {
                    val existing = s.results.map { it.key }.toSet()
                    s.results + rows.filterNot { it.key in existing }
                }
                s.copy(
                    results = merged,
                    nextCursor = nextCursor,
                    hasMore = hasMore,
                    isSearching = false,
                    isLoadingMore = false,
                    errorMessage = null,
                )
            }
        }.onFailure { err ->
            if (searchRefreshCounter.get() != gen || selectedHostId.value != hostId) return@onFailure
            _searchState.update {
                it.copy(
                    isSearching = false,
                    isLoadingMore = false,
                    errorMessage = err.message ?: "搜索失败",
                )
            }
        }
    }

    fun createThread(
        sharedWorkspaceId: String,
        harness: String,
        modelId: String?,
        thinkingLevel: String?,
        firstPrompt: String,
    ) {
        val hostId = selectedHostId.value ?: return
        val cleanPrompt = firstPrompt.trim()
        if (cleanPrompt.isEmpty()) return
        val startEpoch = currentHostEpoch(hostId)
        val startAuthGen = RemoteFileTransfer.currentHostAuthGeneration(hostId)
        val startCapGen = currentHostCapGen(hostId)
        createThreadJob?.cancel()
        _homeState.update { it.copy(isCreatingThread = true, errorMessage = null) }
        createThreadJob = viewModelScope.launch {
            // P1-R4-03 / P1-R5-02: Unified workspace-scoped capability fetch with capGen gate!
            val cached = getCachedCapabilities(hostId, sharedWorkspaceId)
            val capsAttempt = if (cached != null) Result.success(cached)
            else fetchAndStoreScopedCapabilities(hostId, sharedWorkspaceId)
            if (selectedHostId.value != hostId ||
                currentHostEpoch(hostId) != startEpoch ||
                currentHostCapGen(hostId) != startCapGen ||
                RemoteFileTransfer.currentHostAuthGeneration(hostId) != startAuthGen
            ) {
                if (selectedHostId.value == hostId) _homeState.update { it.copy(isCreatingThread = false) }
                return@launch
            }
            val caps = capsAttempt.getOrElse { err ->
                _homeState.update { it.copy(isCreatingThread = false) }
                showToast(err.message ?: "获取工作区权限失败，请重试", P4dToastKind.Warning)
                return@launch
            }
            if (!caps.canCreateAndSend) {
                _homeState.update { it.copy(isCreatingThread = false) }
                showToast("当前工作区未授予新建并发送会话的权限", P4dToastKind.Warning)
                return@launch
            }
            val creationIntent = if (caps.supportsCreationIntent) "interactive" else null
            runCatching {
                PeerClient.createThread(
                    hostId = hostId,
                    sharedWorkspaceId = sharedWorkspaceId,
                    harness = harness,
                    firstPrompt = cleanPrompt,
                    modelId = modelId,
                    thinkingLevel = thinkingLevel,
                    creationIntent = creationIntent,
                )
            }.onSuccess { created ->
                if (selectedHostId.value != hostId) return@onSuccess
                _homeState.update { it.copy(isCreatingThread = false) }
                if (_route.value is P4dRoute.Home) {
                    openThread(
                        hostId = created.hostId,
                        threadId = created.threadId,
                        sharedWorkspaceId = created.sharedWorkspaceId,
                    )
                }
            }.onFailure { err ->
                if (selectedHostId.value != hostId) return@onFailure
                _homeState.update {
                    it.copy(isCreatingThread = false, errorMessage = err.message ?: "新建会话失败")
                }
            }
        }
    }

    // -----------------------------------------------------------------------
    // Thread Detail, Single-Flight Subscription, Ancestry & Pending/Anchor Restore
    // -----------------------------------------------------------------------

    fun openThread(hostId: String, threadId: String, sharedWorkspaceId: String?, initialTitle: String? = null) {
        // P2-R8-02: Actively opening a thread from the visible list abandons any paused deep anchor!
        if (pendingColdStartHomeAnchor != null) {
            pendingColdStartHomeAnchor = null
            indexRefreshPendingAfterColdAnchor = false
        }
        openThreadInternal(
            hostId = hostId,
            threadId = threadId,
            sharedWorkspaceId = sharedWorkspaceId,
            knownStack = null,
            knownTitle = initialTitle,
        )
    }

    fun openChildFromSubSessionsSheet(row: RemoteThreadIndexRow, pathToRow: List<ThreadRef>) {
        closeSubSessionsSheet()
        openThreadInternal(
            hostId = row.summary.hostId,
            threadId = row.summary.threadId,
            sharedWorkspaceId = row.summary.sharedWorkspaceId,
            knownStack = pathToRow,
            knownTitle = row.summary.title,
        )
    }

    /**
     * Navigates directly to a child thread referenced by a `[workbench thread watch]` or
     * `[workbench child stall check]` event card while preserving the current ancestry stack (`WO-198`).
     */
    fun openThreadFromWatchNotice(
        targetHostId: String?,
        threadId: String,
        title: String?,
    ) {
        val cleanThreadId = threadId.trim()
        if (cleanThreadId.isEmpty()) return
        val active = _threadState.value
        val resolvedHostId = targetHostId?.trim()?.takeIf { it.isNotEmpty() } ?: active.hostId
        if (resolvedHostId.isBlank()) return
        if (targetHostId != null && hostStore.findHost(resolvedHostId) == null) {
            showToast("目标主机未在当前设备配对", P4dToastKind.Warning)
            return
        }
        if (resolvedHostId == active.hostId && cleanThreadId == active.threadId) return
        val sameHost = resolvedHostId == active.hostId
        val nextWsId = if (sameHost) active.sharedWorkspaceId else null
        val nextStack = if (sameHost && active.detailStack.isNotEmpty()) {
            val existingIdx = active.detailStack.indexOfFirst {
                it.hostId == resolvedHostId && it.threadId == cleanThreadId
            }
            if (existingIdx >= 0) {
                active.detailStack.take(existingIdx + 1)
            } else {
                active.detailStack + ThreadRef(
                    hostId = resolvedHostId,
                    threadId = cleanThreadId,
                    sharedWorkspaceId = nextWsId,
                    title = title,
                )
            }
        } else {
            null
        }
        openThreadInternal(
            hostId = resolvedHostId,
            threadId = cleanThreadId,
            sharedWorkspaceId = nextWsId,
            knownStack = nextStack,
            knownTitle = title,
        )
    }

    private fun openThreadInternal(
        hostId: String,
        threadId: String,
        sharedWorkspaceId: String?,
        knownStack: List<ThreadRef>?,
        knownTitle: String?,
    ) {
        // P1-R3-05: Advance unified navigationGen and cancel any in-flight deep-link pre-auth!
        navigationGen.incrementAndGet()
        flushPersistedScrollAnchors()
        deepLinkJob?.cancel()
        deepLinkPreBuffer = null

        closeFileViewer()
        closeSubSessionsSheet()
        cancelAllDetailBackgroundJobs()
        filesGen.incrementAndGet()
        filesDirReqGen.incrementAndGet()
        changesReqGen.incrementAndGet()
        unsubscribeActiveIfAny()

        transcriptBySeq.clear()
        isSnapshotReady = false
        pendingSubBuffer = null
        detailInitialInitPending = true
        detailTargetInteractionId = null

        val openGen = openGenerationCounter.incrementAndGet()
        val initialStack = knownStack?.takeIf { it.isNotEmpty() }
            ?: listOf(ThreadRef(hostId, threadId, sharedWorkspaceId, knownTitle))

        val seedRootId = initialStack.first().threadId
        // P1-R3-06: NEVER treat a workspace-filtered `mainRows` row with `childCount == 0` as
        // authoritative host-wide zero! Only seed rollup when unfiltered or non-zero.
        val isHomeWorkspaceFiltered = _homeState.value.selectedWorkspaceId != null
        val seededRollup = _homeState.value.mainRows.firstOrNull {
            it.summary.hostId == hostId && it.summary.threadId == seedRootId
        }?.takeUnless { isHomeWorkspaceFiltered && (it.childCount == 0 || it.directChildCount == 0) }

        val hasSavedAnchor = getScrollAnchor(hostId, threadId)?.anchorItemSeq != null
        persistActiveDetailRoute(hostId, threadId, sharedWorkspaceId)
        _route.value = P4dRoute.ThreadDetail(hostId, threadId, sharedWorkspaceId)
        _threadState.value = ThreadDetailUiState(
            hostId = hostId,
            threadId = threadId,
            detailSessionRevision = detailSessionRevisionCounter.get(),
            sharedWorkspaceId = sharedWorkspaceId,
            detailStack = initialStack,
            pathComplete = true,
            pathLoadFailed = false,
            pathTruncatedAtLimit = false,
            isLoadingPath = true,
            rootRollup = seededRollup,
            isLoading = true,
            isRestoringAnchor = hasSavedAnchor,
            // P1-R5-01: Keep restricted actions disabled until initial subscription & capabilities confirm!
            capabilities = null,
        )
        _filesState.value = FilesDrawerState()

        subscribeAndInstallThread(
            hostId = hostId,
            threadId = threadId,
            sharedWorkspaceId = sharedWorkspaceId,
            afterSeq = null,
            openGen = openGen,
            isInitialOpen = true,
            allowFullFallbackRetry = false,
        )
    }

    private fun resubscribeActiveThread(
        hostId: String,
        threadId: String,
        sharedWorkspaceId: String?,
        afterSeq: Long?,
        allowFullFallbackRetry: Boolean = true,
    ) {
        val openGen = openGenerationCounter.get()
        // P1-R3-04: If initial open setup had not yet finished when cold-connect superseded it,
        // inherit `isInitialOpen = true` so ancestry path & scroll/pending restoration NEVER drop!
        val inheritInitial = detailInitialInitPending
        subscribeAndInstallThread(
            hostId = hostId,
            threadId = threadId,
            sharedWorkspaceId = sharedWorkspaceId,
            afterSeq = if (inheritInitial) null else afterSeq,
            openGen = openGen,
            isInitialOpen = inheritInitial,
            allowFullFallbackRetry = allowFullFallbackRetry,
        )
    }

    /**
     * P1-R2-02 / P1-R3-01 / P1-R3-03 / P1-R3-04:
     * - Allocates a unique `reqGen`, `createdSubRef` (atomic JNI handoff), & dedicated `PendingStreamBuffer`.
     * - Stages snapshot & multi-page `has_newer` catch-up into a local map BEFORE touching shared state.
     * - Checks `(openGen, reqGen, hostId, threadId, hostAuthGen)` after EVERY suspension point & before commit.
     * - Guarantees unsubscription on cancellation even mid-JNI via `createdSubRef` in `finally`.
     * - On offline-revocation reconnect refusal (`isAuthOrVisibilityRevokedError`), immediately purges
     *   stale transcript/capabilities/ancestry; on transient network failure, replays valid old-sub buffer
     *   in read-only mode.
     */
    private fun subscribeAndInstallThread(
        hostId: String,
        threadId: String,
        sharedWorkspaceId: String?,
        afterSeq: Long?,
        openGen: Long,
        isInitialOpen: Boolean,
        allowFullFallbackRetry: Boolean,
    ) {
        activeThreadSubscribeJob?.cancel()
        transcriptRecoveryJob?.cancel()

        val reqGen = threadSubscribeReqGen.incrementAndGet()
        val startAuthGen = RemoteFileTransfer.currentHostAuthGeneration(hostId)
        val oldSubId = _threadState.value.subscriptionId
        val oldEpoch = _threadState.value.connectionEpoch.takeIf { it > 0L }
        val localBuffer = PendingStreamBuffer()
        pendingSubBuffer = reqGen to localBuffer
        isSnapshotReady = false

        // P1-R9-01: Do NOT bind thread subscription validity to `capGen`! A delayed same-epoch
        // `HostStateChanged(connected=true)` bumps `capGen` for capability calibration while leaving
        // the live connection epoch valid; binding here would silently kill S2 & stall the stream!
        // Real disconnects cancel `activeThreadSubscribeJob` + bump `threadSubscribeReqGen` + fail liveStatus.
        fun isCurrentRequest(): Boolean =
            openGenerationCounter.get() == openGen &&
                threadSubscribeReqGen.get() == reqGen &&
                RemoteFileTransfer.currentHostAuthGeneration(hostId) == startAuthGen &&
                _threadState.value.hostId == hostId &&
                _threadState.value.threadId == threadId

        activeThreadSubscribeJob = viewModelScope.launch {
            val createdSubRef = AtomicReference<SubscribeThreadResult?>(null)
            var committed = false
            try {
                PeerClient.ensureInitialized(app)
                val host = hostStore.findHost(hostId)
                val status = runCatching { PeerClient.hostConnectionStatus(hostId) }.getOrNull()
                if (status?.connected != true && host != null) {
                    PeerClient.connectHost(host)
                }
                val preStatus = PeerClient.hostConnectionStatus(hostId)
                if (!preStatus.connected) {
                    throw IllegalStateException("主机当前未连接")
                }
                val reqLiveEpoch = preStatus.connectionEpoch
                // P1-R8-01: NEVER pre-write `lastConnectedHostEpoch` here! Leave reconnect calibration
                // ownership strictly to `handleHostStateChanged(connected=true)`.
                val snapshotNotifVersion = P4dNotificationHelper.currentNotificationVersion()
                if (!isCurrentRequest()) return@launch

                val sub = PeerClient.subscribeThread(
                    hostId = hostId,
                    threadId = threadId,
                    sharedWorkspaceId = sharedWorkspaceId,
                    afterSeq = afterSeq,
                    tailLimit = 60,
                    createdRef = createdSubRef,
                )
                // P1-R7-02: Verify live Rust connection epoch & `sub.connectionEpoch` before staging!
                val subPostStatus = PeerClient.hostConnectionStatus(hostId)
                val subEpochMatches = subPostStatus.connected &&
                    subPostStatus.connectionEpoch == reqLiveEpoch &&
                    (sub.connectionEpoch == 0L || subPostStatus.connectionEpoch == 0L || sub.connectionEpoch == subPostStatus.connectionEpoch)
                if (!subEpochMatches || !isCurrentRequest()) {
                    return@launch
                }

                // Stage into a local map so failure/switch NEVER pollutes shared `transcriptBySeq`!
                val stagedMap = TreeMap<Long, SequencedTranscriptItem>()
                if (afterSeq != null) {
                    stagedMap.putAll(transcriptBySeq)
                }
                sub.snapshot.items.forEach { stagedMap.putRealTranscriptItem(it) }

                if (sub.snapshot.hasNewer) {
                    val caughtUp = catchUpNewerPagesIntoMap(
                        hostId = hostId,
                        threadId = threadId,
                        sharedWorkspaceId = sub.thread.sharedWorkspaceId,
                        startLatestSeq = sub.snapshot.latestSeq ?: stagedMap.lastRealSeqOrNull(),
                        targetMap = stagedMap,
                        isStillValid = ::isCurrentRequest,
                    )
                    if (!isCurrentRequest()) {
                        return@launch
                    }
                    if (!caughtUp) {
                        // Catch-up failed or exhausted 20-page limit: NEVER enter ready state with a missing gap!
                        createdSubRef.getAndSet(null)?.let { orphan ->
                            PeerClient.unsubscribeThreadFireAndForget(hostId, orphan.subscriptionId, orphan.connectionEpoch)
                        }
                        if (afterSeq != null && allowFullFallbackRetry) {
                            resubscribeActiveThread(
                                hostId = hostId,
                                threadId = threadId,
                                sharedWorkspaceId = sub.thread.sharedWorkspaceId,
                                afterSeq = null,
                                allowFullFallbackRetry = false,
                            )
                        } else {
                            _threadState.update { st ->
                                if (st.hostId == hostId && st.threadId == threadId) {
                                    st.copy(
                                        isLoading = false,
                                        isLoadingPath = false,
                                        isRestoringAnchor = false,
                                        errorMessage = "会话增量追平失败，请重试刷新",
                                    )
                                } else st
                            }
                        }
                        return@launch
                    }
                }

                // P1-R8-01 / P1-R9-02 / P1-R10-01:
                // - Distinguish: (a) active capability fetch needed, (b) valid same-epoch cache reuse.
                // - Capture `(capStartGen, capReqGen)` BEFORE fetching/reading cache and RE-VERIFY
                //   ownership AFTER the final `hostConnectionStatus` suspension point!
                // - NEVER fall back to stale cache when an active capability fetch failed!
                val resolvedWsId = sub.thread.sharedWorkspaceId
                val epochChanged = reqLiveEpoch > 0L && (oldEpoch == null || oldEpoch != reqLiveEpoch)
                var capStartGen = currentHostCapGen(hostId)
                var capReqGen = detailCapabilitiesReqGen.get()
                val cachedCapsForReuse = if (!isInitialOpen &&
                    !epochChanged &&
                    _threadState.value.capabilities != null &&
                    _threadState.value.capabilitiesError == null
                ) {
                    getCachedCapabilitiesForLiveEpoch(hostId, resolvedWsId, reqLiveEpoch)
                } else null
                val didFetchCaps = isInitialOpen || epochChanged || cachedCapsForReuse == null
                var freshCaps: RemoteCapabilities? = cachedCapsForReuse
                var freshCapsErr: String? = null
                if (didFetchCaps) {
                    capStartGen = currentHostCapGen(hostId)
                    capReqGen = detailCapabilitiesReqGen.incrementAndGet()
                    val capsRes = fetchAndStoreScopedCapabilities(
                        hostId = hostId,
                        sharedWorkspaceId = resolvedWsId,
                        expectedDetailCapReqGen = capReqGen,
                    )
                    if (!isCurrentRequest()) {
                        return@launch
                    }
                    freshCaps = capsRes.getOrNull()
                    freshCapsErr = capsRes.exceptionOrNull()?.message
                }

                // FINAL atomic validity + live Rust epoch check right before committing state (`P1-R7-02`)!
                val commitLiveStatus = PeerClient.hostConnectionStatus(hostId)
                val commitEpochValid = commitLiveStatus.connected &&
                    commitLiveStatus.connectionEpoch == reqLiveEpoch &&
                    (sub.connectionEpoch == 0L || commitLiveStatus.connectionEpoch == 0L || sub.connectionEpoch == commitLiveStatus.connectionEpoch)
                if (!commitEpochValid || !isCurrentRequest()) {
                    return@launch
                }

                // P1-R10-01: Re-check capability ownership AFTER the final suspension point so a
                // newer calibration owner B (success OR failure) is NEVER overwritten by S2!
                val capsSupersededAtCommit = detailCapabilitiesReqGen.get() != capReqGen ||
                    currentHostCapGen(hostId) != capStartGen

                if (oldSubId != null && oldSubId != sub.subscriptionId) {
                    PeerClient.unsubscribeThreadFireAndForget(hostId, oldSubId, oldEpoch)
                }

                createdSubRef.set(null)
                transcriptBySeq.clear()
                transcriptBySeq.putAll(stagedMap)
                persistActiveDetailRoute(hostId, threadId, resolvedWsId)

                _threadState.update { st ->
                    val updatedStack = st.detailStack.map { ref ->
                        if (ref.hostId == hostId && ref.threadId == threadId) {
                            ref.copy(sharedWorkspaceId = resolvedWsId, title = sub.thread.title)
                        } else ref
                    }
                    val nextCapabilities: RemoteCapabilities?
                    val nextCapabilitiesError: String?
                    if (capsSupersededAtCommit) {
                        // A newer calibration owner owns capabilities/error on this connection —
                        // commit transcript & subscription cleanly without clobbering B's result!
                        nextCapabilities = st.capabilities
                        nextCapabilitiesError = st.capabilitiesError
                    } else if (freshCaps != null) {
                        nextCapabilities = freshCaps
                        nextCapabilitiesError = null
                    } else {
                        // Active capability query genuinely failed — NEVER fall back to old cache!
                        nextCapabilities = null
                        nextCapabilitiesError = freshCapsErr ?: "获取权限配置失败"
                    }
                    st.copy(
                        sharedWorkspaceId = resolvedWsId,
                        subscriptionId = sub.subscriptionId,
                        connectionEpoch = sub.connectionEpoch,
                        summary = sub.thread,
                        detailStack = updatedStack,
                        items = transcriptBySeq.values.toList(),
                        pendingInteractions = sub.pendingInteractions,
                        hasMoreHistory = if (afterSeq == null) sub.snapshot.hasMore else st.hasMoreHistory,
                        isLoading = false,
                        isAccessRevokedOrInaccessible = false,
                        // P1-R5-01: Preserve any `isSending` / `isResolvingInteractionId` started in this openGen!
                        errorMessage = null,
                        capabilities = nextCapabilities,
                        capabilitiesError = nextCapabilitiesError,
                    )
                }

                committed = true
                isSnapshotReady = true
                observeThreadRunStateTransition(
                    hostId = hostId,
                    threadId = threadId,
                    sharedWorkspaceId = resolvedWsId,
                    nextState = sub.thread.state,
                    allowAutoDequeue = !isInitialOpen && sub.pendingInteractions.isEmpty(),
                )
                if (pendingSubBuffer?.first == reqGen) {
                    pendingSubBuffer = null
                }
                val replayedResolvedIds = LinkedHashSet<String>()
                for (ev in localBuffer.events) {
                    val subMatches = ev.subscriptionId == 0L || ev.subscriptionId == sub.subscriptionId
                    val epochMatches = ev.connectionEpoch == 0L || sub.connectionEpoch == 0L || ev.connectionEpoch == sub.connectionEpoch
                    if (subMatches && epochMatches) {
                        if (ev.eventJson.optString("update_type") == "interaction_resolved") {
                            ev.eventJson.optString("interaction_id").takeIf { it.isNotBlank() }?.let(replayedResolvedIds::add)
                        }
                        // P1-R5-04 / P1-R6-03: Merge state only during replay; reconcile ONCE post-replay!
                        applyThreadStreamEvent(ev, syncNotifications = false)
                    }
                }
                if (localBuffer.overflowed) {
                    recoverLaggedTranscript(openGen)
                }

                // P1-R4-06 / P1-R6-03: Cancel exact replayed resolved IDs, then reconcile snapshot
                // capped at `snapshotNotifVersion` so newer IO-posted notifications are NEVER cancelled!
                val postReplayPending = _threadState.value.pendingInteractions
                for (resolvedId in replayedResolvedIds) {
                    P4dNotificationHelper.cancelNotificationIfMatchingInteraction(app, hostId, threadId, resolvedId)
                }
                syncThreadActionNotificationsForPending(
                    hostId = hostId,
                    threadId = threadId,
                    pending = postReplayPending,
                    maxVersionToCancel = snapshotNotifVersion,
                )

                // P1-R3-04 + P1-R3-08: Run initial open setup with clear scroll priority:
                // Priority 1: Pending interaction locate (`targetInteractionId` / pending cards)
                // Priority 2: Persisted `itemSeq` scroll anchor restore
                // Priority 3: Default scroll to bottom
                val shouldRunInitialSetup = isInitialOpen || detailInitialInitPending
                if (shouldRunInitialSetup) {
                    detailInitialInitPending = false
                }
                val activeTargetInteractionId = detailTargetInteractionId
                if (postReplayPending.isNotEmpty() || !activeTargetInteractionId.isNullOrBlank()) {
                    _threadState.update { it.copy(isRestoringAnchor = false) }
                    locatePendingJob?.cancel()
                    locatePendingJob = viewModelScope.launch {
                        locateTailOutsidePendingInteractions(
                            expectedGen = openGen,
                            maxPages = MAX_LOCATE_PENDING_PAGES,
                            jumpToFound = true,
                            targetInteractionId = activeTargetInteractionId,
                        )
                    }
                } else if (shouldRunInitialSetup) {
                    val savedAnchor = getScrollAnchor(hostId, threadId)
                    if (savedAnchor?.anchorItemSeq != null) {
                        _threadState.update { it.copy(isRestoringAnchor = true) }
                        anchorRestoreJob?.cancel()
                        anchorRestoreJob = viewModelScope.launch {
                            restoreSavedScrollAnchorBySeq(openGen, savedAnchor)
                        }
                    } else {
                        _threadState.update { it.copy(isRestoringAnchor = false) }
                    }
                } else {
                    _threadState.update { it.copy(isRestoringAnchor = false) }
                }

                if (!capsSupersededAtCommit) {
                    val effectiveCaps = freshCaps
                    if (shouldRunInitialSetup) {
                        if (effectiveCaps?.supportsThreadIndex == true) {
                            scheduleThreadPathReload(hostId, threadId, openGen)
                            launch { ensureThreadIndexSubscription(hostId, effectiveCaps) }
                        } else {
                            _threadState.update { it.copy(isLoadingPath = false) }
                        }
                    } else if (epochChanged || (reqLiveEpoch > 0L && activeIndexSub?.connectionEpoch != reqLiveEpoch)) {
                        // P1-R8-01: Non-initial resubscribe that discovered a new epoch must also restore
                        // thread-index subscription & revalidate ancestry path on the new connection!
                        if (effectiveCaps?.supportsThreadIndex == true) {
                            scheduleThreadPathReload(hostId, threadId, openGen)
                            launch { ensureThreadIndexSubscription(hostId, effectiveCaps) }
                        } else {
                            _threadState.update { it.copy(isLoadingPath = false) }
                        }
                    }
                    if (effectiveCaps?.supportsContextProposals == true) {
                        refreshPendingContextProposals(
                            hostId = hostId,
                            threadId = threadId,
                            sharedWorkspaceId = resolvedWsId,
                            expectedOpenGen = openGen,
                            capabilities = effectiveCaps,
                        )
                    }
                    if (effectiveCaps?.supportsPinnedOutputs == true) {
                        refreshPinnedOutputs(
                            hostId = hostId,
                            threadId = threadId,
                            sharedWorkspaceId = resolvedWsId,
                            expectedOpenGen = openGen,
                            capabilities = effectiveCaps,
                        )
                    } else {
                        _threadState.update { st ->
                            if (st.hostId == hostId && st.threadId == threadId && st.pinnedOutputs.isNotEmpty()) {
                                st.copy(pinnedOutputs = emptyList())
                            } else st
                        }
                    }
                }
            } catch (e: CancellationException) {
                throw e
            } catch (err: Throwable) {
                if (!isCurrentRequest()) return@launch
                if (pendingSubBuffer?.first == reqGen) {
                    pendingSubBuffer = null
                }
                if (isAuthOrVisibilityRevokedError(err)) {
                    // P1-R4-01: Reuse unified purge helper (advances openGen & resets isSending/isResolving!)
                    lastConnectedHostEpoch.remove(hostId)
                    clearHostCapabilities(hostId)
                    RemoteFileTransfer.clearHostCache(app, hostId)
                    com.pocket4d.mobile.ui.ChatImageThumbnailCache.clearHost(hostId)
                    purgeActiveThreadDetailForInaccessibleOrRevoked(
                        hostId = hostId,
                        threadId = threadId,
                        sharedWorkspaceId = sharedWorkspaceId,
                        keepReloading = false,
                        errorMessage = "该会话已撤权、归档或不再可见：${err.message ?: "权限被拒绝"}",
                        calledFromSubscribeJob = true,
                    )
                } else if (isInitialOpen) {
                    detailInitialInitPending = false
                    _threadState.update {
                        it.copy(
                            isLoading = false,
                            isLoadingPath = false,
                            isRestoringAnchor = false,
                            pathComplete = false,
                            pathLoadFailed = true,
                            capabilities = null,
                            errorMessage = err.message ?: "加载会话失败",
                        )
                    }
                } else {
                    // P1-R8-02: When discarding the old subscription handle on transient resubscribe
                    // failure, explicitly unsubscribe `oldSubId + oldEpoch` so zero orphan remains on
                    // an alive connection, then mark detail read-only until Retry re-subscribes!
                    if (oldSubId != null) {
                        PeerClient.unsubscribeThreadFireAndForget(hostId, oldSubId, oldEpoch)
                    }
                    _threadState.update { st ->
                        if (st.hostId == hostId && st.threadId == threadId) {
                            st.copy(
                                subscriptionId = null,
                                connectionEpoch = 0L,
                                // P2-R9-01: Always clear `isLoading` on non-initial resubscribe failure too!
                                isLoading = false,
                                isLoadingPath = false,
                                capabilities = null,
                                capabilitiesError = "重连校准失败，请点击重试重新订阅会话",
                            )
                        } else st
                    }
                    isSnapshotReady = true
                }
            } finally {
                if (!committed) {
                    createdSubRef.getAndSet(null)?.let { orphan ->
                        PeerClient.unsubscribeThreadFireAndForget(
                            hostId = hostId,
                            subscriptionId = orphan.subscriptionId,
                            connectionEpoch = orphan.connectionEpoch.takeIf { it > 0L },
                        )
                    }
                    // P1-R9-01: Guarantee that exiting uncommitted while STILL owning `(openGen, reqGen)`
                    // NEVER strands `isSnapshotReady = false` with an unconsumed buffer!
                    if (openGenerationCounter.get() == openGen &&
                        threadSubscribeReqGen.get() == reqGen &&
                        _threadState.value.hostId == hostId &&
                        _threadState.value.threadId == threadId
                    ) {
                        if (pendingSubBuffer?.first == reqGen) {
                            pendingSubBuffer = null
                        }
                        if (!isSnapshotReady) {
                            isSnapshotReady = true
                            val curSubId = _threadState.value.subscriptionId
                            if (curSubId != null && curSubId == oldSubId) {
                                val replayedResolvedIds = LinkedHashSet<String>()
                                for (ev in localBuffer.events) {
                                    val subMatches = ev.subscriptionId == 0L || ev.subscriptionId == oldSubId
                                    val epochMatches = ev.connectionEpoch == 0L || oldEpoch == null || ev.connectionEpoch == oldEpoch
                                    if (subMatches && epochMatches) {
                                        if (ev.eventJson.optString("update_type") == "interaction_resolved") {
                                            ev.eventJson.optString("interaction_id").takeIf { it.isNotBlank() }?.let(replayedResolvedIds::add)
                                        }
                                        applyThreadStreamEvent(ev, syncNotifications = false)
                                    }
                                }
                                for (resolvedId in replayedResolvedIds) {
                                    P4dNotificationHelper.cancelNotificationIfMatchingInteraction(app, hostId, threadId, resolvedId)
                                }
                                if (localBuffer.overflowed) {
                                    recoverLaggedTranscript(openGen)
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    private suspend fun catchUpNewerPagesIntoMap(
        hostId: String,
        threadId: String,
        sharedWorkspaceId: String?,
        startLatestSeq: Long?,
        targetMap: TreeMap<Long, SequencedTranscriptItem>,
        isStillValid: () -> Boolean,
    ): Boolean {
        var latestSeq = startLatestSeq ?: return false
        for (pageIdx in 0 until MAX_CATCHUP_PAGES) {
            if (!isStillValid()) return false
            val newerPage = try {
                PeerClient.loadTranscriptSnapshot(
                    hostId = hostId,
                    threadId = threadId,
                    sharedWorkspaceId = sharedWorkspaceId,
                    afterSeq = latestSeq,
                    limit = 80,
                )
            } catch (e: CancellationException) {
                throw e
            } catch (_: Throwable) {
                return false
            }
            if (!isStillValid()) return false
            newerPage.items.forEach { targetMap.putRealTranscriptItem(it) }
            val nextLatest = newerPage.latestSeq ?: newerPage.items.maxOfOrNull { it.itemSeq }
            if (!newerPage.hasNewer) return true
            if (nextLatest == null || nextLatest == latestSeq) return false
            latestSeq = nextLatest
        }
        return false
    }

    fun retryDetailCapabilities() {
        val detail = _threadState.value
        if (detail.hostId.isBlank() || detail.threadId.isBlank()) return
        // P1-R8-02: If detail currently has NO active subscription (e.g. after disconnect or
        // transient resubscribe failure), re-establish authoritative thread subscription FIRST
        // (which also refreshes capabilities & index) instead of querying caps into an unsubscribed view!
        if (detail.subscriptionId == null) {
            _threadState.update {
                it.copy(
                    isLoading = it.items.isEmpty(),
                    capabilitiesError = null,
                    errorMessage = null,
                )
            }
            resubscribeActiveThread(
                hostId = detail.hostId,
                threadId = detail.threadId,
                sharedWorkspaceId = detail.sharedWorkspaceId,
                afterSeq = null,
                allowFullFallbackRetry = false,
            )
            return
        }
        val gen = openGenerationCounter.get()
        val wsId = detail.sharedWorkspaceId
        detailCapabilitiesJob?.cancel()
        detailCapabilitiesJob = viewModelScope.launch {
            val outcome = fetchDetailCapabilitiesOwned(
                hostId = detail.hostId,
                threadId = detail.threadId,
                sharedWorkspaceId = wsId,
                expectedOpenGen = gen,
            )
            if (outcome.superseded || openGenerationCounter.get() != gen || _threadState.value.threadId != detail.threadId) {
                return@launch
            }
            val caps = outcome.caps
            if (caps != null && caps.supportsThreadIndex) {
                scheduleThreadPathReload(detail.hostId, detail.threadId, gen)
                launch { ensureThreadIndexSubscription(detail.hostId, caps) }
            }
            if (caps?.supportsPinnedOutputs == true) {
                refreshPinnedOutputs(
                    hostId = detail.hostId,
                    threadId = detail.threadId,
                    sharedWorkspaceId = wsId,
                    expectedOpenGen = gen,
                    capabilities = caps,
                )
            } else {
                _threadState.update { st ->
                    if (st.hostId == detail.hostId && st.threadId == detail.threadId && st.pinnedOutputs.isNotEmpty()) {
                        st.copy(pinnedOutputs = emptyList())
                    } else st
                }
            }
        }
    }

    /**
     * P1-R2-12 / P2-R3-03: Pulls older pages via `before_seq` until the saved `anchorItemSeq` is loaded into
     * `transcriptBySeq`, then exposes `anchorTargetSeq` + `anchorTargetOffset`. If 15-page budget runs out
     * before reaching `targetSeq`, exposes `anchorRestoreExhausted = true` so the user can continue loading!
     */
    private suspend fun restoreSavedScrollAnchorBySeq(
        expectedGen: Long,
        saved: ThreadScrollAnchor,
    ) {
        val targetSeq = saved.anchorItemSeq ?: run {
            if (openGenerationCounter.get() == expectedGen) {
                _threadState.update { it.copy(isRestoringAnchor = false) }
            }
            return
        }
        val detail = _threadState.value
        val startAuthGen = RemoteFileTransfer.currentHostAuthGeneration(detail.hostId)
        var hasMore = detail.hasMoreHistory
        var pages = 0
        _threadState.update { it.copy(isRestoringAnchor = true, anchorRestoreExhausted = false) }
        try {
            while (hasMore && pages < MAX_ANCHOR_RESTORE_PAGES) {
                if (openGenerationCounter.get() != expectedGen ||
                    RemoteFileTransfer.currentHostAuthGeneration(detail.hostId) != startAuthGen
                ) return
                val earliest = transcriptBySeq.firstRealSeqOrNull() ?: break
                if (targetSeq >= earliest) break
                val page = try {
                    PeerClient.loadTranscriptSnapshot(
                        hostId = detail.hostId,
                        threadId = detail.threadId,
                        sharedWorkspaceId = detail.sharedWorkspaceId,
                        beforeSeq = earliest,
                        limit = 50,
                    )
                } catch (e: CancellationException) {
                    throw e
                } catch (_: Throwable) {
                    break
                }
                if (openGenerationCounter.get() != expectedGen ||
                    RemoteFileTransfer.currentHostAuthGeneration(detail.hostId) != startAuthGen
                ) return
                if (page.items.isEmpty()) break
                page.items.forEach { transcriptBySeq.putRealTranscriptItem(it) }
                hasMore = page.hasMore
                _threadState.update {
                    it.copy(
                        items = transcriptBySeq.values.toList(),
                        hasMoreHistory = hasMore,
                    )
                }
                pages++
            }
            if (openGenerationCounter.get() != expectedGen ||
                RemoteFileTransfer.currentHostAuthGeneration(detail.hostId) != startAuthGen
            ) return
            val reached = transcriptBySeq.containsKey(targetSeq) ||
                (transcriptBySeq.firstRealSeqOrNull() ?: Long.MAX_VALUE) <= targetSeq
            if (reached) {
                _threadState.update {
                    it.copy(
                        anchorTargetSeq = targetSeq,
                        anchorTargetOffset = saved.firstVisibleOffset,
                        anchorRestoreExhausted = false,
                    )
                }
            } else if (hasMore) {
                _threadState.update { it.copy(anchorRestoreExhausted = true) }
            }
        } finally {
            if (openGenerationCounter.get() == expectedGen) {
                _threadState.update { it.copy(isRestoringAnchor = false) }
            }
        }
    }

    fun continueLocatingPendingInteractions() {
        val detail = _threadState.value
        if (detail.isLocatingPending || (detail.pendingInteractions.isEmpty() && detailTargetInteractionId.isNullOrBlank())) return
        val gen = openGenerationCounter.get()
        locatePendingJob?.cancel()
        locatePendingJob = viewModelScope.launch {
            locateTailOutsidePendingInteractions(
                expectedGen = gen,
                maxPages = 15,
                jumpToFound = true,
                targetInteractionId = detailTargetInteractionId,
            )
        }
    }

    /**
     * P1-R2-05 / P1-R3-08: Locates pending interaction cards outside the tail window via `before_seq`.
     * When [targetInteractionId] is provided (e.g. clicking a concrete approval notification while a
     * concurrent question also exists), prioritizes locating and scrolling to THAT exact interaction ID!
     */
    private suspend fun locateTailOutsidePendingInteractions(
        expectedGen: Long,
        maxPages: Int = MAX_LOCATE_PENDING_PAGES,
        jumpToFound: Boolean = true,
        targetInteractionId: String? = null,
    ) {
        val current = _threadState.value
        val startAuthGen = RemoteFileTransfer.currentHostAuthGeneration(current.hostId)
        val pendingIds = current.pendingInteractions.map { it.id }.toSet()
        val effectiveTargetId = targetInteractionId?.takeIf { it.isNotBlank() }
        // P1-R4-06: If a specific clicked notification interaction is already resolved / absent from
        // the authoritative pending set, inform the user cleanly instead of jumping to an unrelated card!
        if (effectiveTargetId != null && effectiveTargetId !in pendingIds) {
            detailTargetInteractionId = null
            showToast("该提醒对应的待处理交互已处理", P4dToastKind.Information)
            return
        }
        val desiredIds = when {
            effectiveTargetId != null -> setOf(effectiveTargetId)
            pendingIds.isNotEmpty() -> pendingIds
            else -> return
        }

        fun findLocatedSeq(): Long? {
            if (effectiveTargetId != null) {
                transcriptBySeq.values.lastOrNull { seqItem ->
                    val item = seqItem.item
                    item is TranscriptItem.Interaction && item.card.id == effectiveTargetId
                }?.let { return it.itemSeq }
            }
            return transcriptBySeq.values.lastOrNull { seqItem ->
                val item = seqItem.item
                item is TranscriptItem.Interaction && item.card.id in desiredIds
            }?.itemSeq
        }

        val missingIds = desiredIds.toMutableSet()
        for (seqItem in transcriptBySeq.values) {
            val item = seqItem.item
            if (item is TranscriptItem.Interaction) {
                missingIds.remove(item.card.id)
            }
        }
        if (missingIds.isEmpty()) {
            val found = findLocatedSeq()
            if (jumpToFound && found != null) {
                detailTargetInteractionId = null
                _threadState.update {
                    it.copy(
                        pendingLocateTargetSeq = found,
                        pendingLocateExhausted = false,
                        anchorTargetSeq = null,
                        anchorRestoreExhausted = false,
                    )
                }
            }
            return
        }
        if (!current.hasMoreHistory) {
            detailTargetInteractionId = null
            return
        }

        _threadState.update { it.copy(isLocatingPending = true, pendingLocateExhausted = false) }
        try {
            var hasMore = current.hasMoreHistory
            var pages = 0
            while (missingIds.isNotEmpty() && hasMore && pages < maxPages) {
                if (openGenerationCounter.get() != expectedGen ||
                    RemoteFileTransfer.currentHostAuthGeneration(current.hostId) != startAuthGen
                ) return
                val earliest = transcriptBySeq.firstRealSeqOrNull() ?: break
                val page = try {
                    PeerClient.loadTranscriptSnapshot(
                        hostId = current.hostId,
                        threadId = current.threadId,
                        sharedWorkspaceId = current.sharedWorkspaceId,
                        beforeSeq = earliest,
                        limit = 40,
                    )
                } catch (e: CancellationException) {
                    throw e
                } catch (_: Throwable) {
                    break
                }
                if (openGenerationCounter.get() != expectedGen ||
                    RemoteFileTransfer.currentHostAuthGeneration(current.hostId) != startAuthGen
                ) return
                if (page.items.isEmpty()) break
                page.items.forEach { seqItem ->
                    transcriptBySeq.putRealTranscriptItem(seqItem)
                    val item = seqItem.item
                    if (item is TranscriptItem.Interaction) {
                        missingIds.remove(item.card.id)
                    }
                }
                hasMore = page.hasMore
                _threadState.update {
                    it.copy(
                        items = transcriptBySeq.values.toList(),
                        hasMoreHistory = hasMore,
                    )
                }
                pages++
            }
            if (openGenerationCounter.get() == expectedGen &&
                RemoteFileTransfer.currentHostAuthGeneration(current.hostId) == startAuthGen
            ) {
                val found = findLocatedSeq()
                if (found != null) {
                    detailTargetInteractionId = null
                }
                _threadState.update {
                    it.copy(
                        pendingLocateTargetSeq = if (jumpToFound) found else it.pendingLocateTargetSeq,
                        pendingLocateExhausted = missingIds.isNotEmpty() && hasMore,
                        anchorTargetSeq = if (jumpToFound && found != null) null else it.anchorTargetSeq,
                    )
                }
            }
        } finally {
            if (openGenerationCounter.get() == expectedGen) {
                _threadState.update { it.copy(isLocatingPending = false) }
            }
        }
    }

    private fun scheduleThreadPathReload(hostId: String, threadId: String, expectedGen: Long) {
        // P1-R10-02: Shared entry guard BEFORE cancelling any live `threadPathJob` so a stale
        // coroutine can NEVER cancel a newly opened thread's ancestry query!
        val curRoute = _route.value
        val curDetail = _threadState.value
        if (openGenerationCounter.get() != expectedGen ||
            curRoute !is P4dRoute.ThreadDetail ||
            curRoute.hostId != hostId ||
            curRoute.threadId != threadId ||
            curDetail.hostId != hostId ||
            curDetail.threadId != threadId
        ) {
            return
        }
        threadPathJob?.cancel()
        threadPathJob = viewModelScope.launch {
            loadThreadPath(hostId, threadId, expectedGen)
        }
    }

    /**
     * P1-R4-05: Retries path resolution starting strictly from the current target thread
     * (distinct from `loadMoreAncestors`, which is strictly for 64-level upward continuation).
     */
    fun retryCurrentThreadPath() {
        val detail = _threadState.value
        if (detail.hostId.isBlank() || detail.threadId.isBlank() || detail.isLoadingPath) return
        _threadState.update { it.copy(isLoadingPath = true, pathLoadFailed = false) }
        scheduleThreadPathReload(detail.hostId, detail.threadId, openGenerationCounter.get())
    }

    /**
     * P1-R2-03 / P1-R3-06: Authoritative server ancestry path!
     * Always replaces `detailStack` with the server's continuous authorized segment and forces a
     * host-wide `refreshDetailRootRollup(forceRemote = true)` so cross-workspace sub-sessions are
     * never hidden by Home's workspace filter.
     */
    private suspend fun loadThreadPath(
        hostId: String,
        threadId: String,
        expectedGen: Long,
    ) {
        val startAuthGen = RemoteFileTransfer.currentHostAuthGeneration(hostId)
        val pathRes = try {
            Result.success(
                PeerClient.getThreadPath(
                    hostId = hostId,
                    threadId = threadId,
                    sharedWorkspaceId = null,
                )
            )
        } catch (e: CancellationException) {
            throw e
        } catch (t: Throwable) {
            Result.failure(t)
        }
        if (openGenerationCounter.get() != expectedGen ||
            RemoteFileTransfer.currentHostAuthGeneration(hostId) != startAuthGen
        ) return
        pathRes.onSuccess { res ->
            val nodes = res.nodes.map { n ->
                ThreadRef(
                    hostId = res.hostId.ifBlank { hostId },
                    threadId = n.threadId,
                    sharedWorkspaceId = n.sharedWorkspaceId,
                    title = n.title,
                )
            }
            val truncatedAtLimit = !res.complete && nodes.size >= 64
            if (nodes.isNotEmpty()) {
                val prevRootId = _threadState.value.detailStack.firstOrNull()?.threadId
                val newRootId = nodes.first().threadId
                val rootChanged = prevRootId != null && prevRootId != newRootId

                if (rootChanged && _subSessionsState.value.isOpen && _subSessionsState.value.rootThreadId == prevRootId) {
                    closeSubSessionsSheet()
                }
                _threadState.update { st ->
                    st.copy(
                        detailStack = nodes,
                        pathComplete = res.complete,
                        pathLoadFailed = false,
                        pathTruncatedAtLimit = truncatedAtLimit,
                        isLoadingPath = false,
                        rootRollup = if (rootChanged) null else st.rootRollup,
                        rootRollupIncomplete = if (rootChanged) false else st.rootRollupIncomplete,
                    )
                }
                // P1-R3-06: Always query host-wide scope so cross-workspace descendants are never hidden!
                refreshDetailRootRollup(hostId, newRootId, expectedGen, forceRemote = true)
            } else {
                _threadState.update {
                    it.copy(
                        pathComplete = res.complete,
                        pathLoadFailed = false,
                        pathTruncatedAtLimit = false,
                        isLoadingPath = false,
                    )
                }
            }
        }.onFailure { err ->
            if (isAuthOrVisibilityRevokedError(err)) {
                // P1-R4-05: Target thread itself was archived, deleted, or revoked -> purge stale
                // transcript, capabilities, files, sub-sessions sheet, AND clickable old ancestors!
                purgeActiveThreadDetailForInaccessibleOrRevoked(
                    hostId = hostId,
                    threadId = threadId,
                    sharedWorkspaceId = _threadState.value.sharedWorkspaceId,
                    keepReloading = false,
                    errorMessage = "当前会话已归档、删除或不再可见：${err.message ?: "无法访问"}",
                    calledFromPathJob = true,
                )
            } else {
                _threadState.update {
                    it.copy(
                        pathComplete = false,
                        pathLoadFailed = true,
                        pathTruncatedAtLimit = false,
                        isLoadingPath = false,
                    )
                }
            }
        }
    }

    fun loadMoreAncestors() {
        val detail = _threadState.value
        val oldest = detail.detailStack.firstOrNull() ?: return
        if (detail.isLoadingPath || detail.pathComplete) return
        val gen = openGenerationCounter.get()
        val startAuthGen = RemoteFileTransfer.currentHostAuthGeneration(detail.hostId)
        _threadState.update { it.copy(isLoadingPath = true) }

        threadPathJob?.cancel()
        threadPathJob = viewModelScope.launch {
            try {
                val res = PeerClient.getThreadPath(
                    hostId = detail.hostId,
                    threadId = oldest.threadId,
                    sharedWorkspaceId = null,
                )
                if (openGenerationCounter.get() != gen ||
                    RemoteFileTransfer.currentHostAuthGeneration(detail.hostId) != startAuthGen
                ) return@launch
                val upperNodes = res.nodes.map { n ->
                    ThreadRef(
                        hostId = res.hostId.ifBlank { detail.hostId },
                        threadId = n.threadId,
                        sharedWorkspaceId = n.sharedWorkspaceId,
                        title = n.title,
                    )
                }
                // P1-R2-03 / P1-R5-03: Only splice when server verifies overlap at `oldest.threadId`;
                // otherwise strip untrusted ancestors and reload authoritative continuous path from target!
                val hasVerifiedOverlap = upperNodes.lastOrNull()?.threadId == oldest.threadId
                if (!hasVerifiedOverlap) {
                    if (_subSessionsState.value.isOpen && _subSessionsState.value.rootHostId == detail.hostId) {
                        closeSubSessionsSheet()
                    }
                    val currentOnly = listOf(
                        ThreadRef(
                            hostId = detail.hostId,
                            threadId = detail.threadId,
                            sharedWorkspaceId = _threadState.value.sharedWorkspaceId,
                            title = _threadState.value.summary?.title,
                        )
                    )
                    _threadState.update { st ->
                        if (st.hostId == detail.hostId && st.threadId == detail.threadId) {
                            st.copy(
                                detailStack = currentOnly,
                                pathComplete = false,
                                pathLoadFailed = false,
                                pathTruncatedAtLimit = false,
                                isLoadingPath = true,
                                rootRollup = null,
                                rootRollupIncomplete = false,
                            )
                        } else st
                    }
                    loadThreadPath(detail.hostId, detail.threadId, gen)
                    return@launch
                }
                val prevRootId = _threadState.value.detailStack.firstOrNull()?.threadId
                _threadState.update { st ->
                    val existingIds = st.detailStack.map { it.threadId }.toSet()
                    val prefix = upperNodes.dropLast(1).filterNot { it.threadId in existingIds }
                    val nextStack = prefix + st.detailStack
                    st.copy(
                        detailStack = nextStack,
                        pathComplete = res.complete,
                        pathLoadFailed = false,
                        pathTruncatedAtLimit = !res.complete && upperNodes.size >= 64,
                        isLoadingPath = false,
                    )
                }
                val newRootId = _threadState.value.detailStack.firstOrNull()?.threadId ?: return@launch
                if (newRootId != prevRootId && _subSessionsState.value.isOpen) {
                    closeSubSessionsSheet()
                }
                refreshDetailRootRollup(detail.hostId, newRootId, gen, forceRemote = true)
            } catch (e: CancellationException) {
                throw e
            } catch (err: Throwable) {
                if (openGenerationCounter.get() != gen ||
                    RemoteFileTransfer.currentHostAuthGeneration(detail.hostId) != startAuthGen
                ) return@launch
                if (isAuthOrVisibilityRevokedError(err)) {
                    // P1-R5-03: Oldest ancestor was archived/deleted/revoked -> strip untrusted
                    // ancestors, close stale sub-sessions sheet & clear rollup, then reload
                    // authoritative continuous suffix from current target (or purge if target is gone)!
                    if (_subSessionsState.value.isOpen && _subSessionsState.value.rootHostId == detail.hostId) {
                        closeSubSessionsSheet()
                    }
                    val currentOnly = listOf(
                        ThreadRef(
                            hostId = detail.hostId,
                            threadId = detail.threadId,
                            sharedWorkspaceId = _threadState.value.sharedWorkspaceId,
                            title = _threadState.value.summary?.title,
                        )
                    )
                    _threadState.update { st ->
                        if (st.hostId == detail.hostId && st.threadId == detail.threadId) {
                            st.copy(
                                detailStack = currentOnly,
                                pathComplete = false,
                                pathLoadFailed = false,
                                pathTruncatedAtLimit = false,
                                isLoadingPath = true,
                                rootRollup = null,
                                rootRollupIncomplete = false,
                            )
                        } else st
                    }
                    loadThreadPath(detail.hostId, detail.threadId, gen)
                } else {
                    _threadState.update { it.copy(isLoadingPath = false, pathLoadFailed = true) }
                }
            }
        }
    }

    /**
     * P1-R2-04 / P1-R3-06: Always queries host-wide (`sharedWorkspaceId = null`) on detail so a
     * workspace-filtered `mainRows` row showing 0 children in Workspace A NEVER hides cross-workspace
     * sub-sessions in Workspace B!
     */
    private suspend fun refreshDetailRootRollup(
        hostId: String,
        rootThreadId: String,
        expectedGen: Long,
        forceRemote: Boolean = false,
    ) {
        val startAuthGen = RemoteFileTransfer.currentHostAuthGeneration(hostId)
        val homeFiltered = _homeState.value.selectedWorkspaceId != null
        if (!forceRemote && !homeFiltered) {
            val authoritative = _homeState.value.mainRows.firstOrNull {
                it.summary.hostId == hostId &&
                    it.summary.threadId == rootThreadId &&
                    (it.childCount ?: 0) > 0
            }
            if (authoritative != null) {
                if (openGenerationCounter.get() != expectedGen) return
                _threadState.update { st ->
                    if (st.hostId == hostId && (st.detailStack.firstOrNull()?.threadId ?: st.threadId) == rootThreadId) {
                        st.copy(rootRollup = authoritative, rootRollupIncomplete = false)
                    } else st
                }
                return
            }
        }

        val protoCaps = getHostProtocolCapabilities(hostId)
        if (protoCaps?.supportsThreadIndex != true) return
        val res = try {
            Result.success(
                PeerClient.listThreadIndex(
                    hostId = hostId,
                    view = ThreadIndexView.CHILDREN,
                    sharedWorkspaceId = null,
                    parentThreadId = rootThreadId,
                    limit = 50,
                )
            )
        } catch (e: CancellationException) {
            throw e
        } catch (t: Throwable) {
            Result.failure(t)
        }
        res.onSuccess { childrenRes ->
            if (openGenerationCounter.get() != expectedGen ||
                RemoteFileTransfer.currentHostAuthGeneration(hostId) != startAuthGen
            ) return@onSuccess
            val currentDetail = _threadState.value
            val currentRootId = currentDetail.detailStack.firstOrNull()?.threadId ?: currentDetail.threadId
            if (currentDetail.hostId != hostId || currentRootId != rootThreadId) return@onSuccess

            val rootSummary = currentDetail.rootRollup?.summary ?: currentDetail.summary ?: return@onSuccess
            if (childrenRes.hasMore) {
                _threadState.update { st ->
                    st.copy(
                        rootRollupIncomplete = true,
                        rootRollup = (st.rootRollup ?: RemoteThreadIndexRow(summary = rootSummary)).copy(
                            directChildCount = null,
                            childCount = null,
                            runningChildCount = null,
                            attentionChildCount = null,
                        ),
                    )
                }
            } else {
                val directCount = childrenRes.rows.size
                val totalKids = childrenRes.rows.sumOf { 1 + (it.childCount ?: 0) }
                val runningKids = childrenRes.rows.sumOf {
                    (if (it.summary.state.isRunning) 1 else 0) + (it.runningChildCount ?: 0)
                }
                val attentionKids = childrenRes.rows.sumOf {
                    (if (it.selfNeedsAttention) 1 else 0) + (it.attentionChildCount ?: 0)
                }
                _threadState.update { st ->
                    st.copy(
                        rootRollupIncomplete = false,
                        rootRollup = (st.rootRollup ?: RemoteThreadIndexRow(summary = rootSummary)).copy(
                            directChildCount = directCount,
                            childCount = totalKids,
                            runningChildCount = runningKids,
                            attentionChildCount = attentionKids,
                        ),
                    )
                }
            }
        }
    }

    // -----------------------------------------------------------------------
    // Sub-sessions Secondary BottomSheet (`P1-R2-04`, `P2-R2-04`, `P2-R3-05`)
    // -----------------------------------------------------------------------

    fun openSubSessionsSheet() {
        val detail = _threadState.value
        val rootRef = detail.detailStack.firstOrNull()
            ?: ThreadRef(detail.hostId, detail.threadId, detail.sharedWorkspaceId, detail.summary?.title)
        val rootTitle = rootRef.title?.takeIf { it.isNotBlank() }
            ?: detail.rootRollup?.summary?.title
            ?: detail.summary?.title
            ?: if (detail.pathComplete) "主会话" else "上级会话"

        cancelSubSessionsJobs()
        val sheetGen = subSessionsGen.incrementAndGet()
        val protoCaps = getHostProtocolCapabilities(rootRef.hostId)
        val isLegacy = protoCaps != null && !protoCaps.supportsThreadIndex

        _subSessionsState.value = SubSessionsState(
            isOpen = true,
            rootHostId = rootRef.hostId,
            rootThreadId = rootRef.threadId,
            rootTitle = rootTitle,
            rootWorkspaceId = rootRef.sharedWorkspaceId ?: detail.sharedWorkspaceId,
            rootPathComplete = detail.pathComplete,
            filterMode = SubSessionFilterMode.ALL,
            expandedParents = setOf(rootRef.threadId),
            isLegacyIncomplete = isLegacy,
            automationAnchorSink = automationAnchorSink,
        )
        if (isLegacy) {
            scanLegacySubTreeSingleFlight(expectedSheetGen = sheetGen, targetPages = 1, appendNextPage = false)
        } else {
            loadChildrenForParent(parentThreadId = rootRef.threadId, cursor = null, expectedSheetGen = sheetGen)
        }

        if (protoCaps?.supportsThreadIndexEvents != true) {
            subSessionsPollJob = viewModelScope.launch {
                while (_subSessionsState.value.isOpen && subSessionsGen.get() == sheetGen) {
                    delay(5_000L)
                    if (_subSessionsState.value.isOpen && subSessionsGen.get() == sheetGen) {
                        refreshOpenSubSessions(fromPoller = true)
                    }
                }
            }
        }
    }

    fun closeSubSessionsSheet() {
        subSessionsGen.incrementAndGet()
        cancelSubSessionsJobs()
        _subSessionsState.update {
            it.copy(
                isOpen = false,
                pendingAutomationAnchorThreadId = null,
                pendingAutomationAnchorOffset = 0,
            )
        }
    }

    private fun cancelSubSessionsJobs() {
        subSessionsPollJob?.cancel()
        subSessionsPollJob = null
        legacySheetScanJob?.cancel()
        legacySheetScanJob = null
        automationSheetJob?.cancel()
        automationSheetJob = null
        automationSheetLoadMoreJob?.cancel()
        automationSheetLoadMoreJob = null
        subSessionChildrenJobs.values.forEach { it.cancel() }
        subSessionChildrenJobs.clear()
        subSessionChildPollPending.clear()
        legacyScanPollPending = false
        automationPollPending = false
        automationAnchorThreadId = null
        automationAnchorUpdatedAtMs = null
        automationAnchorOffset = 0
        automationUserDragging = false
        subSessionChildReqGens.values.forEach { it.incrementAndGet() }
    }

    fun setSubSessionFilterMode(mode: SubSessionFilterMode) {
        val current = _subSessionsState.value
        if (current.filterMode == mode) return
        val protoCaps = getHostProtocolCapabilities(current.rootHostId.ifBlank { _threadState.value.hostId })
        if (mode == SubSessionFilterMode.AUTOMATION && protoCaps?.supportsThreadIndex != true) {
            showToast("当前主机版本不支持定时自动会话查询", P4dToastKind.Warning)
            return
        }
        cancelSubSessionsJobs()
        val sheetGen = subSessionsGen.incrementAndGet()
        val isLegacy = protoCaps != null && !protoCaps.supportsThreadIndex
        _subSessionsState.update {
            it.copy(
                filterMode = mode,
                childrenByParent = emptyMap(),
                expandedParents = setOf(it.rootThreadId),
                automationRows = emptyList(),
                automationNextCursor = null,
                automationHasMore = false,
                automationLoadedPages = 1,
                pendingAutomationAnchorThreadId = null,
                pendingAutomationAnchorOffset = 0,
                automationError = null,
                isLegacyIncomplete = isLegacy,
            )
        }
        if (mode == SubSessionFilterMode.AUTOMATION) {
            loadAutomationSessionsForSheet(cursor = null, expectedSheetGen = sheetGen)
        } else if (isLegacy) {
            if (_subSessionsState.value.legacyScannedThreads.isNotEmpty()) {
                _subSessionsState.update { cur ->
                    val rebuilt = rebuildLegacySubTreePages(
                        allThreads = cur.legacyScannedThreads,
                        expandedParents = cur.expandedParents,
                        attentionOnly = mode == SubSessionFilterMode.ATTENTION,
                    )
                    cur.copy(childrenByParent = rebuilt)
                }
            } else {
                scanLegacySubTreeSingleFlight(expectedSheetGen = sheetGen, targetPages = 1, appendNextPage = false)
            }
        } else {
            loadChildrenForParent(parentThreadId = current.rootThreadId, cursor = null, expectedSheetGen = sheetGen)
        }
        if (protoCaps?.supportsThreadIndexEvents != true) {
            subSessionsPollJob = viewModelScope.launch {
                while (_subSessionsState.value.isOpen && subSessionsGen.get() == sheetGen) {
                    delay(5_000L)
                    if (_subSessionsState.value.isOpen && subSessionsGen.get() == sheetGen) {
                        refreshOpenSubSessions(fromPoller = true)
                    }
                }
            }
        }
    }

    fun toggleSubSessionParentExpanded(parentThreadId: String) {
        val current = _subSessionsState.value
        val expanded = parentThreadId in current.expandedParents
        if (expanded) {
            _subSessionsState.update { it.copy(expandedParents = it.expandedParents - parentThreadId) }
        } else {
            val nextExpanded = current.expandedParents + parentThreadId
            if (current.isLegacyIncomplete) {
                // P2-R3-05: Legacy expanded parents share the SINGLE sheet-level scanned thread snapshot!
                _subSessionsState.update { cur ->
                    val rebuilt = rebuildLegacySubTreePages(
                        allThreads = cur.legacyScannedThreads,
                        expandedParents = nextExpanded,
                        attentionOnly = cur.filterMode == SubSessionFilterMode.ATTENTION,
                    )
                    cur.copy(expandedParents = nextExpanded, childrenByParent = rebuilt)
                }
                if (current.legacyScannedThreads.isEmpty()) {
                    scanLegacySubTreeSingleFlight(
                        expectedSheetGen = subSessionsGen.get(),
                        targetPages = current.legacyScannedPages.coerceAtLeast(1),
                        appendNextPage = false,
                    )
                }
            } else {
                _subSessionsState.update { it.copy(expandedParents = nextExpanded) }
                if (current.childrenByParent[parentThreadId] == null) {
                    loadChildrenForParent(
                        parentThreadId = parentThreadId,
                        cursor = null,
                        expectedSheetGen = subSessionsGen.get(),
                    )
                }
            }
        }
    }

    fun loadMoreSubSessionChildren(parentThreadId: String) {
        val page = _subSessionsState.value.childrenByParent[parentThreadId] ?: return
        val cursor = page.nextCursor ?: return
        if (!page.hasMore || page.isLoading) return
        loadChildrenForParent(
            parentThreadId = parentThreadId,
            cursor = cursor,
            expectedSheetGen = subSessionsGen.get(),
        )
    }

    fun loadMoreLegacySubSessions() {
        val st = _subSessionsState.value
        if (!st.isLegacyIncomplete || !st.legacyHasMore || st.isLoadingMoreLegacy) return
        scanLegacySubTreeSingleFlight(
            expectedSheetGen = subSessionsGen.get(),
            targetPages = st.legacyScannedPages + 1,
            appendNextPage = true,
        )
    }

    fun refreshOpenSubSessions(fromPoller: Boolean = false) {
        val st = _subSessionsState.value
        if (!st.isOpen) return
        val sheetGen = subSessionsGen.get()
        if (st.filterMode == SubSessionFilterMode.AUTOMATION) {
            // P2-R11-03: Periodic 5s poller yields to BOTH initial/refresh AND manual load-more
            // tasks; explicit invalidations coalesce instead of cancelling manual pagination; and
            // background refreshes preserve loaded multi-page depth without locking load-more!
            val automationBusy = automationSheetJob?.isActive == true ||
                automationSheetLoadMoreJob?.isActive == true
            if (automationBusy) {
                if (!fromPoller) {
                    automationPollPending = true
                }
            } else {
                loadAutomationSessionsForSheet(
                    cursor = null,
                    expectedSheetGen = sheetGen,
                    preserveDepthOnRefresh = true,
                    isBackgroundPoll = fromPoller,
                )
            }
        } else if (st.isLegacyIncomplete) {
            // P2-R4-02 / P2-R10-01: Never cancel an in-flight manual/slow legacy scan; periodic
            // 5s poller yields without chaining endless zero-gap re-scans!
            if (legacySheetScanJob?.isActive == true) {
                if (!fromPoller) {
                    legacyScanPollPending = true
                }
                return
            }
            scanLegacySubTreeSingleFlight(
                expectedSheetGen = sheetGen,
                targetPages = st.legacyScannedPages.coerceAtLeast(1),
                appendNextPage = false,
            )
        } else {
            st.expandedParents.forEach { parentId ->
                // P2-R9-05 / P2-R10-01:
                // - Explicit invalidations (`fromPoller = false`) coalesce one follow-up refresh.
                // - Periodic 5s poller (`fromPoller = true`) yields if a job is already active
                //   (never cancelling slow refreshes AND never chaining back-to-back zero-gap
                //   refreshes), and runs silently (`isBackgroundPoll = true`) so manual "加载更多"
                //   always stays visible, clickable, and able to preempt polling!
                if (subSessionChildrenJobs[parentId]?.isActive == true) {
                    if (!fromPoller) {
                        subSessionChildPollPending.add(parentId)
                    }
                } else {
                    loadChildrenForParent(
                        parentThreadId = parentId,
                        cursor = null,
                        expectedSheetGen = sheetGen,
                        preserveTailOnRefresh = true,
                        isBackgroundPoll = fromPoller,
                    )
                }
            }
        }
    }

    /**
     * P2-R3-05 / P2-R4-02: Sheet-level single-flight legacy thread tree scanner!
     * Serializes initial load, 5s refresh, and "继续扫描" through `legacySheetScanJob`, coalescing
     * any 5s poll tick that arrives during a slow scan so manual continuation is never interrupted.
     */
    private fun scanLegacySubTreeSingleFlight(
        expectedSheetGen: Long,
        targetPages: Int,
        appendNextPage: Boolean,
    ) {
        val st = _subSessionsState.value
        val hostId = st.rootHostId.ifBlank { _threadState.value.hostId }
        if (hostId.isBlank()) return
        val filterMode = st.filterMode

        legacySheetScanJob?.cancel()
        legacyScanPollPending = false
        _subSessionsState.update { cur ->
            if (!cur.isOpen) cur
            else if (appendNextPage) cur.copy(isLoadingMoreLegacy = true)
            else {
                val rootPrev = cur.childrenByParent[cur.rootThreadId] ?: SubSessionChildrenPage()
                cur.copy(
                    isLoadingMoreLegacy = false,
                    childrenByParent = cur.childrenByParent + (
                        cur.rootThreadId to rootPrev.copy(isLoading = true, errorMessage = null)
                    ),
                )
            }
        }

        legacySheetScanJob = viewModelScope.launch {
            try {
                val curSnapshot = _subSessionsState.value
                val collected = mutableListOf<RemoteThreadSummary>()
                val seenKeys = HashSet<ThreadKey>()
                var nextCur: String? = null
                var more = false
                var pagesDone = 0

                if (appendNextPage && !curSnapshot.legacyNextCursor.isNullOrBlank()) {
                    for (t in curSnapshot.legacyScannedThreads) {
                        if (seenKeys.add(t.key)) collected.add(t)
                    }
                    pagesDone = curSnapshot.legacyScannedPages
                    val legacy = PeerClient.listThreads(
                        hostId = hostId,
                        cursor = curSnapshot.legacyNextCursor,
                        limit = 100,
                    )
                    if (subSessionsGen.get() != expectedSheetGen || !_subSessionsState.value.isOpen) return@launch
                    for (t in legacy.threads) {
                        if (seenKeys.add(t.key)) collected.add(t)
                    }
                    pagesDone++
                    nextCur = legacy.nextCursor?.takeIf { it.isNotBlank() && legacy.hasMore }
                    more = nextCur != null
                } else {
                    // P2-R7-04 / P2-R8-03 / P2-R9-04: Refresh full loaded depth without truncating
                    // beyond 100 pages and without splicing stale tails!
                    val pagesToScan = targetPages.coerceAtLeast(1)
                    for (p in 0 until pagesToScan) {
                        val legacy = PeerClient.listThreads(hostId = hostId, cursor = nextCur, limit = 100)
                        if (subSessionsGen.get() != expectedSheetGen || !_subSessionsState.value.isOpen) return@launch
                        for (t in legacy.threads) {
                            if (seenKeys.add(t.key)) collected.add(t)
                        }
                        pagesDone++
                        nextCur = legacy.nextCursor?.takeIf { it.isNotBlank() && legacy.hasMore }
                        more = nextCur != null
                        if (!more) break
                    }
                }

                if (subSessionsGen.get() != expectedSheetGen || !_subSessionsState.value.isOpen) return@launch
                _subSessionsState.update { cur ->
                    if (!cur.isOpen || cur.rootHostId != hostId || cur.filterMode != filterMode) cur
                    else {
                        val rebuilt = rebuildLegacySubTreePages(
                            allThreads = collected,
                            expandedParents = cur.expandedParents,
                            attentionOnly = cur.filterMode == SubSessionFilterMode.ATTENTION,
                        )
                        cur.copy(
                            isLegacyIncomplete = true,
                            legacyScannedThreads = collected,
                            legacyScannedPages = pagesDone.coerceAtLeast(1),
                            legacyNextCursor = nextCur,
                            legacyHasMore = more,
                            isLoadingMoreLegacy = false,
                            childrenByParent = rebuilt,
                        )
                    }
                }
                if (legacyScanPollPending && subSessionsGen.get() == expectedSheetGen && _subSessionsState.value.isOpen) {
                    legacyScanPollPending = false
                    val latestSt = _subSessionsState.value
                    scanLegacySubTreeSingleFlight(
                        expectedSheetGen = expectedSheetGen,
                        targetPages = latestSt.legacyScannedPages.coerceAtLeast(1),
                        appendNextPage = false,
                    )
                }
            } catch (e: CancellationException) {
                throw e
            } catch (err: Throwable) {
                legacyScanPollPending = false
                if (subSessionsGen.get() != expectedSheetGen || !_subSessionsState.value.isOpen) return@launch
                _subSessionsState.update { cur ->
                    val rootPrev = cur.childrenByParent[cur.rootThreadId] ?: SubSessionChildrenPage()
                    cur.copy(
                        isLoadingMoreLegacy = false,
                        childrenByParent = if (appendNextPage) cur.childrenByParent else {
                            cur.childrenByParent + (
                                cur.rootThreadId to rootPrev.copy(
                                    isLoading = false,
                                    errorMessage = err.message ?: "加载子会话失败",
                                )
                            )
                        },
                    )
                }
            }
        }
    }

    /**
     * P1-R2-04 / P2-R2-04 / P2-R3-05:
     * - Per-parent monotonic request counter + direct `CancellationException` propagation.
     * - Tracks exact `loadedPages` fetched (never estimating from `rows.size / 50`) so short
     *   budget-capped server pages never drop loaded tail items on refresh!
     */
    private fun loadChildrenForParent(
        parentThreadId: String,
        cursor: String?,
        expectedSheetGen: Long,
        preserveTailOnRefresh: Boolean = false,
        isBackgroundPoll: Boolean = false,
    ) {
        val st = _subSessionsState.value
        val hostId = st.rootHostId.ifBlank { _threadState.value.hostId }
        if (hostId.isBlank()) return
        val filterMode = st.filterMode
        val statusFilter = if (filterMode == SubSessionFilterMode.ATTENTION) ThreadStatusFilter.ATTENTION else null
        val prevPage = st.childrenByParent[parentThreadId] ?: SubSessionChildrenPage()
        val reqCounter = subSessionChildReqGens.getOrPut(parentThreadId) { AtomicLong(0L) }
        val reqGen = reqCounter.incrementAndGet()

        val protoCaps = getHostProtocolCapabilities(hostId)
        if (protoCaps?.supportsThreadIndex != true) {
            scanLegacySubTreeSingleFlight(
                expectedSheetGen = expectedSheetGen,
                targetPages = st.legacyScannedPages.coerceAtLeast(1),
                appendNextPage = false,
            )
            return
        }

        subSessionChildrenJobs[parentThreadId]?.cancel()
        subSessionChildPollPending.remove(parentThreadId)
        // P2-R10-01: Keep `isLoading = false` during silent background poll refreshes when rows
        // are already visible so manual "加载更多子会话" stays reachable and immediately preempts!
        if (!isBackgroundPoll || prevPage.rows.isEmpty()) {
            _subSessionsState.update { cur ->
                if (!cur.isOpen) cur
                else cur.copy(
                    childrenByParent = cur.childrenByParent + (
                        parentThreadId to prevPage.copy(isLoading = true, errorMessage = null)
                    )
                )
            }
        }

        fun isCurrentChildReq(): Boolean {
            val cur = _subSessionsState.value
            return subSessionsGen.get() == expectedSheetGen &&
                reqCounter.get() == reqGen &&
                cur.isOpen &&
                cur.rootHostId == hostId &&
                cur.filterMode == filterMode
        }

        subSessionChildrenJobs[parentThreadId] = viewModelScope.launch {
            try {
                if (cursor == null && preserveTailOnRefresh && prevPage.loadedPages > 1) {
                    // P2-R7-04 / P2-R8-03 / P2-R9-04: Refresh full loaded depth cleanly without
                    // truncating deep pages and without splicing stale tails!
                    val pagesToFetch = prevPage.loadedPages.coerceAtLeast(1)
                    val freshRows = mutableListOf<RemoteThreadIndexRow>()
                    val seenIds = HashSet<String>()
                    var nextCur: String? = null
                    var hasMore = false
                    var fetchedPages = 0
                    for (p in 0 until pagesToFetch) {
                        val res = PeerClient.listThreadIndex(
                            hostId = hostId,
                            view = ThreadIndexView.CHILDREN,
                            sharedWorkspaceId = null,
                            parentThreadId = parentThreadId,
                            status = statusFilter,
                            cursor = nextCur,
                            limit = 50,
                        )
                        if (!isCurrentChildReq()) return@launch
                        for (r in res.rows) {
                            if (seenIds.add(r.summary.threadId)) freshRows.add(r)
                        }
                        fetchedPages++
                        nextCur = res.nextCursor?.takeIf { it.isNotBlank() && res.hasMore }
                        hasMore = nextCur != null
                        if (!hasMore) break
                    }
                    if (!isCurrentChildReq()) return@launch
                    _subSessionsState.update { s ->
                        s.copy(
                            childrenByParent = s.childrenByParent + (
                                parentThreadId to SubSessionChildrenPage(
                                    rows = freshRows,
                                    nextCursor = nextCur,
                                    hasMore = hasMore,
                                    isLoading = false,
                                    errorMessage = null,
                                    loadedPages = fetchedPages.coerceAtLeast(1),
                                )
                            )
                        )
                    }
                } else {
                    val res = PeerClient.listThreadIndex(
                        hostId = hostId,
                        view = ThreadIndexView.CHILDREN,
                        sharedWorkspaceId = null,
                        parentThreadId = parentThreadId,
                        status = statusFilter,
                        cursor = cursor,
                        limit = 50,
                    )
                    if (!isCurrentChildReq()) return@launch
                    val cleanNext = res.nextCursor?.takeIf { it.isNotBlank() && res.hasMore }
                    _subSessionsState.update { s ->
                        val prev = s.childrenByParent[parentThreadId]
                        val existingRows = if (cursor != null) prev?.rows.orEmpty() else emptyList()
                        val existingIds = existingRows.map { it.summary.threadId }.toSet()
                        val added = res.rows.filterNot { it.summary.threadId in existingIds }
                        val merged = existingRows + added
                        val nextLoadedPages = if (cursor != null) (prev?.loadedPages ?: 1) + 1 else 1
                        s.copy(
                            childrenByParent = s.childrenByParent + (
                                parentThreadId to SubSessionChildrenPage(
                                    rows = merged,
                                    nextCursor = cleanNext,
                                    hasMore = cleanNext != null,
                                    isLoading = false,
                                    errorMessage = null,
                                    loadedPages = nextLoadedPages,
                                )
                            )
                        )
                    }
                }
                // P2-R9-05 / P2-R10-01: Drain any explicit invalidation coalesced for this parent
                // while the previous request ran, silently so manual pagination stays unblocked!
                if (subSessionChildPollPending.remove(parentThreadId) &&
                    isCurrentChildReq() &&
                    parentThreadId in _subSessionsState.value.expandedParents
                ) {
                    loadChildrenForParent(
                        parentThreadId = parentThreadId,
                        cursor = null,
                        expectedSheetGen = expectedSheetGen,
                        preserveTailOnRefresh = true,
                        isBackgroundPoll = true,
                    )
                }
            } catch (e: CancellationException) {
                throw e
            } catch (err: Throwable) {
                subSessionChildPollPending.remove(parentThreadId)
                if (!isCurrentChildReq()) return@launch
                _subSessionsState.update { s ->
                    s.copy(
                        childrenByParent = s.childrenByParent + (
                            parentThreadId to prevPage.copy(
                                isLoading = false,
                                errorMessage = err.message ?: "加载子会话失败",
                            )
                        )
                    )
                }
            }
        }
    }

    private fun rebuildLegacySubTreePages(
        allThreads: List<RemoteThreadSummary>,
        expandedParents: Set<String>,
        attentionOnly: Boolean,
    ): Map<String, SubSessionChildrenPage> {
        val byParent = allThreads
            .filter { !it.parentThreadId.isNullOrBlank() }
            .groupBy { it.parentThreadId!! }

        fun countDescendants(id: String, visited: MutableSet<String>): Triple<Int, Int, Int> {
            val kids = byParent[id].orEmpty()
            var total = 0
            var running = 0
            var attn = 0
            for (k in kids) {
                if (!visited.add(k.threadId)) continue
                total++
                if (k.state.isRunning) running++
                if (k.selfNeedsAttention) attn++
                val (subT, subR, subA) = countDescendants(k.threadId, visited)
                total += subT
                running += subR
                attn += subA
            }
            return Triple(total, running, attn)
        }

        val out = HashMap<String, SubSessionChildrenPage>()
        for (parentId in expandedParents) {
            val direct = byParent[parentId].orEmpty()
                .map { summary ->
                    val (descTotal, descRunning, descAttn) = countDescendants(summary.threadId, mutableSetOf(summary.threadId))
                    val directKids = byParent[summary.threadId].orEmpty().size
                    RemoteThreadIndexRow(
                        summary = summary,
                        isDelegated = true,
                        directChildCount = directKids.takeIf { it > 0 },
                        childCount = descTotal.takeIf { it > 0 },
                        runningChildCount = descRunning.takeIf { descTotal > 0 },
                        attentionChildCount = descAttn.takeIf { descTotal > 0 },
                    )
                }
                .filter { !attentionOnly || it.hasAnyAttention }
            out[parentId] = SubSessionChildrenPage(
                rows = direct,
                nextCursor = null,
                hasMore = false,
                isLoading = false,
                errorMessage = null,
            )
        }
        return out
    }

    fun loadMoreAutomationSessionsForSheet() {
        val st = _subSessionsState.value
        val cursor = st.automationNextCursor ?: return
        if (!st.automationHasMore || st.isLoadingAutomation || st.isLoadingMoreAutomation) return
        loadAutomationSessionsForSheet(cursor = cursor, expectedSheetGen = subSessionsGen.get())
    }

    private fun loadAutomationSessionsForSheet(
        cursor: String?,
        expectedSheetGen: Long,
        preserveDepthOnRefresh: Boolean = false,
        isBackgroundPoll: Boolean = false,
    ) {
        val st = _subSessionsState.value
        val hostId = st.rootHostId.ifBlank { _threadState.value.hostId }
        if (hostId.isBlank()) return
        val minPagesToRefresh = if (cursor == null && preserveDepthOnRefresh) {
            st.automationLoadedPages.coerceAtLeast(1)
        } else 1
        val maxPagesToRefresh = minPagesToRefresh + MAX_ANCHOR_SHIFT_EXTRA_PAGES
        if (cursor == null) {
            automationSheetJob?.cancel()
            automationSheetLoadMoreJob?.cancel()
            automationPollPending = false
            // P2-R11-03: Keep `isLoadingAutomation = false` during silent background polls when
            // rows are already visible so manual "加载更多定时会话" stays reachable and preemptive!
            if (!isBackgroundPoll || st.automationRows.isEmpty()) {
                _subSessionsState.update { it.copy(isLoadingAutomation = true, automationError = null) }
            }
        } else {
            // Manual pagination immediately preempts any silent background refresh!
            automationSheetJob?.cancel()
            automationSheetLoadMoreJob?.cancel()
            _subSessionsState.update { it.copy(isLoadingMoreAutomation = true, automationError = null) }
        }

        val reqGen = automationReqGen.incrementAndGet()
        fun isCurrentAutomationReq(): Boolean {
            val cur = _subSessionsState.value
            return subSessionsGen.get() == expectedSheetGen &&
                automationReqGen.get() == reqGen &&
                cur.isOpen &&
                cur.rootHostId == hostId &&
                cur.filterMode == SubSessionFilterMode.AUTOMATION
        }

        val job = viewModelScope.launch {
            try {
                if (cursor == null && preserveDepthOnRefresh) {
                    // P2-R12-05 / P2-R13-02: Cover at least loaded depth + bounded extra pages,
                    // re-reading the LATEST live visible anchor after EVERY page so if the user
                    // scrolled from A to B mid-refresh and B shifted past `minPagesToRefresh`, we
                    // continue fetching until B is hit or `(updated_at_ms DESC, id ASC)` boundary
                    // proves B is absent (never splicing stale tails!).
                    val freshRows = mutableListOf<RemoteThreadIndexRow>()
                    val seenKeys = HashSet<ThreadKey>()
                    var nextCur: String? = null
                    var hasMore = false
                    var fetchedPages = 0
                    for (p in 0 until maxPagesToRefresh) {
                        if (p > 0 && p % MAX_DEEP_REFRESH_PAGES == 0) kotlinx.coroutines.yield()
                        val res = PeerClient.listThreadIndex(
                            hostId = hostId,
                            view = ThreadIndexView.ALL,
                            sharedWorkspaceId = st.rootWorkspaceId,
                            originGroup = ThreadOriginGroup.AUTOMATION,
                            cursor = nextCur,
                            limit = 50,
                        )
                        if (!isCurrentAutomationReq()) return@launch
                        for (r in res.rows) {
                            if (seenKeys.add(r.key)) {
                                freshRows.add(r)
                            }
                        }
                        fetchedPages++
                        nextCur = res.nextCursor?.takeIf { it.isNotBlank() && res.hasMore }
                        hasMore = nextCur != null
                        if (!hasMore) break
                        if (p + 1 >= minPagesToRefresh) {
                            val liveTid = automationAnchorThreadId
                            val liveTs = automationAnchorUpdatedAtMs
                            val liveFound = liveTid.isNullOrBlank() ||
                                freshRows.any { it.summary.threadId == liveTid }
                            val livePassedBoundary = !liveFound &&
                                !liveTid.isNullOrBlank() &&
                                liveTs != null &&
                                liveTs > 0L &&
                                freshRows.any { r ->
                                    val ts = r.summary.updatedAtMs
                                    ts < liveTs || (ts == liveTs && r.summary.threadId > liveTid)
                                }
                            if (liveFound || livePassedBoundary) break
                        }
                    }
                    if (!isCurrentAutomationReq()) return@launch
                    _subSessionsState.update { s ->
                        // P2-R13-03: Explicitly emit one-shot scroll restore target when the user
                        // is stationary and their current visible anchor shifted index in the
                        // refreshed list (handles >190-item shifts outside Compose's key window!).
                        val liveTid = automationAnchorThreadId
                        val prevIdx = if (liveTid != null) {
                            s.automationRows.indexOfFirst { it.summary.threadId == liveTid }
                        } else -1
                        val newIdx = if (liveTid != null) {
                            freshRows.indexOfFirst { it.summary.threadId == liveTid }
                        } else -1
                        val shouldRestoreAnchor = !automationUserDragging &&
                            liveTid != null &&
                            prevIdx >= 0 &&
                            newIdx >= 0 &&
                            newIdx != prevIdx
                        val keepExistingPending = !automationUserDragging &&
                            !shouldRestoreAnchor &&
                            s.pendingAutomationAnchorThreadId != null &&
                            freshRows.any { it.summary.threadId == s.pendingAutomationAnchorThreadId }
                        s.copy(
                            automationRows = freshRows,
                            automationNextCursor = nextCur,
                            automationHasMore = hasMore,
                            automationLoadedPages = fetchedPages.coerceAtLeast(1),
                            pendingAutomationAnchorThreadId = when {
                                shouldRestoreAnchor -> liveTid
                                keepExistingPending -> s.pendingAutomationAnchorThreadId
                                else -> null
                            },
                            pendingAutomationAnchorOffset = when {
                                shouldRestoreAnchor -> automationAnchorOffset
                                keepExistingPending -> s.pendingAutomationAnchorOffset
                                else -> 0
                            },
                            isLoadingAutomation = false,
                            isLoadingMoreAutomation = false,
                            automationError = null,
                        )
                    }
                } else {
                    val res = PeerClient.listThreadIndex(
                        hostId = hostId,
                        view = ThreadIndexView.ALL,
                        sharedWorkspaceId = st.rootWorkspaceId,
                        originGroup = ThreadOriginGroup.AUTOMATION,
                        cursor = cursor,
                        limit = 50,
                    )
                    if (!isCurrentAutomationReq()) return@launch
                    val cleanNext = res.nextCursor?.takeIf { it.isNotBlank() && res.hasMore }
                    _subSessionsState.update { s ->
                        val merged = if (cursor == null) {
                            res.rows
                        } else {
                            val existing = s.automationRows.map { it.key }.toSet()
                            s.automationRows + res.rows.filterNot { it.key in existing }
                        }
                        val nextLoadedPages = if (cursor == null) 1 else s.automationLoadedPages + 1
                        s.copy(
                            automationRows = merged,
                            automationNextCursor = cleanNext,
                            automationHasMore = cleanNext != null,
                            automationLoadedPages = nextLoadedPages,
                            isLoadingAutomation = false,
                            isLoadingMoreAutomation = false,
                            automationError = null,
                        )
                    }
                }
                if (automationPollPending && isCurrentAutomationReq()) {
                    automationPollPending = false
                    loadAutomationSessionsForSheet(
                        cursor = null,
                        expectedSheetGen = expectedSheetGen,
                        preserveDepthOnRefresh = true,
                        isBackgroundPoll = true,
                    )
                }
            } catch (e: CancellationException) {
                throw e
            } catch (err: Throwable) {
                // P2-R12-04: Verify task ownership BEFORE touching `automationPollPending`!
                // If an explicit index invalidation was coalesced during this request and the
                // failure is retryable, clear the flag and drain ONE follow-up refresh cleanly.
                if (!isCurrentAutomationReq()) return@launch
                val shouldDrainPending = automationPollPending && !isAuthOrVisibilityRevokedError(err)
                automationPollPending = false
                _subSessionsState.update {
                    it.copy(
                        isLoadingAutomation = false,
                        isLoadingMoreAutomation = false,
                        automationError = if (shouldDrainPending) null else (err.message ?: "加载定时会话失败"),
                    )
                }
                if (shouldDrainPending) {
                    loadAutomationSessionsForSheet(
                        cursor = null,
                        expectedSheetGen = expectedSheetGen,
                        preserveDepthOnRefresh = true,
                        isBackgroundPoll = true,
                    )
                }
            }
        }
        if (cursor == null) automationSheetJob = job else automationSheetLoadMoreJob = job
    }

    // -----------------------------------------------------------------------
    // Unsubscribe, Backward Pagination & Thread Mutations (`P1-R2-12`)
    // -----------------------------------------------------------------------

    private fun unsubscribeActiveIfAny() {
        val current = _threadState.value
        val subId = current.subscriptionId ?: return
        val hostId = current.hostId
        val epoch = current.connectionEpoch.takeIf { it > 0L }
        _threadState.update { it.copy(subscriptionId = null) }
        cleanupScope.launch {
            runCatching { PeerClient.unsubscribeThread(hostId, subId, epoch) }
        }
    }

    fun loadOlderHistory() {
        val current = _threadState.value
        if (current.isLoadingOlder || !current.hasMoreHistory) return
        val earliest = transcriptBySeq.firstRealSeqOrNull() ?: return
        val gen = openGenerationCounter.get()
        val startAuthGen = RemoteFileTransfer.currentHostAuthGeneration(current.hostId)
        _threadState.update { it.copy(isLoadingOlder = true) }
        olderHistoryJob?.cancel()
        olderHistoryJob = viewModelScope.launch {
            try {
                val page = PeerClient.loadTranscriptSnapshot(
                    hostId = current.hostId,
                    threadId = current.threadId,
                    sharedWorkspaceId = current.sharedWorkspaceId,
                    beforeSeq = earliest,
                    limit = 40,
                )
                // P1-R3-01: Verify BOTH openGen AND hostAuthGen so revoked history responses NEVER write back!
                if (openGenerationCounter.get() != gen ||
                    RemoteFileTransfer.currentHostAuthGeneration(current.hostId) != startAuthGen ||
                    _threadState.value.hostId != current.hostId ||
                    _threadState.value.threadId != current.threadId
                ) {
                    return@launch
                }
                page.items.forEach { transcriptBySeq.putRealTranscriptItem(it) }
                _threadState.update {
                    it.copy(
                        items = transcriptBySeq.values.toList(),
                        hasMoreHistory = page.hasMore,
                        isLoadingOlder = false,
                    )
                }
            } catch (e: CancellationException) {
                throw e
            } catch (err: Throwable) {
                if (openGenerationCounter.get() != gen ||
                    RemoteFileTransfer.currentHostAuthGeneration(current.hostId) != startAuthGen ||
                    _threadState.value.threadId != current.threadId
                ) {
                    return@launch
                }
                _threadState.update { it.copy(isLoadingOlder = false, errorMessage = err.message) }
            }
        }
    }

    private fun cancelAttachmentUploadsForHost(hostId: String) {
        val toCancel = attachmentUploadJobs.entries.filter { it.value.first.hostId == hostId }
        toCancel.forEach { (localId, entry) ->
            entry.second.cancel()
            attachmentUploadJobs.remove(localId)
        }
        _pendingAttachmentsByThread.update { map ->
            map.filterKeys { it.hostId != hostId }
        }
        _composerAttachmentErrorByThread.update { map ->
            map.filterKeys { it.hostId != hostId }
        }
    }

    fun dismissComposerAttachmentError(hostId: String, threadId: String) {
        val key = ThreadKey(hostId, threadId)
        _composerAttachmentErrorByThread.update { it - key }
    }

    fun removePendingAttachment(hostId: String, threadId: String, localId: String) {
        attachmentUploadJobs.remove(localId)?.second?.cancel()
        val key = ThreadKey(hostId, threadId)
        _pendingAttachmentsByThread.update { map ->
            val currentList = map[key] ?: return@update map
            val nextList = currentList.filterNot { it.localId == localId }
            if (nextList.isEmpty()) map - key else map + (key to nextList)
        }
    }

    fun uploadLocalAttachment(uri: Uri, purpose: RemoteUploadPurpose) {
        val current = _threadState.value
        if (current.capabilities?.canSendMessage != true) {
            showToast("当前授权不允许发送消息或上传附件", P4dToastKind.Warning)
            return
        }
        val hostId = current.hostId
        val threadId = current.threadId
        val sharedWorkspaceId = current.sharedWorkspaceId
            ?.takeIf { it.isNotBlank() }
            ?: current.summary?.sharedWorkspaceId?.takeIf { it.isNotBlank() }
        if (hostId.isBlank() || threadId.isBlank() || sharedWorkspaceId.isNullOrBlank()) {
            showToast("当前会话缺少工作区信息，暂无法上传附件", P4dToastKind.Warning)
            return
        }

        val key = ThreadKey(hostId, threadId)
        val existingList = _pendingAttachmentsByThread.value[key].orEmpty()
        if (purpose == RemoteUploadPurpose.IMAGE &&
            existingList.count { it.purpose == RemoteUploadPurpose.IMAGE } >= MAX_PENDING_IMAGES_PER_MESSAGE
        ) {
            val msg = "单条消息最多附加 $MAX_PENDING_IMAGES_PER_MESSAGE 张图片"
            _composerAttachmentErrorByThread.update { it + (key to msg) }
            showToast(msg, P4dToastKind.Warning)
            return
        }
        if (purpose == RemoteUploadPurpose.FILE &&
            existingList.count { it.purpose == RemoteUploadPurpose.FILE } >= MAX_PENDING_FILES_PER_MESSAGE
        ) {
            val msg = "单条消息最多附加 $MAX_PENDING_FILES_PER_MESSAGE 个文件"
            _composerAttachmentErrorByThread.update { it + (key to msg) }
            showToast(msg, P4dToastKind.Warning)
            return
        }

        val startAuthGen = RemoteFileTransfer.currentHostAuthGeneration(hostId)
        val localId = "att-${UUID.randomUUID()}"
        val placeholder = PendingLocalAttachment(
            localId = localId,
            purpose = purpose,
            displayName = if (purpose == RemoteUploadPurpose.IMAGE) "正在读取图片…" else "正在读取文件…",
            state = PendingAttachmentUploadState.UPLOADING,
        )
        _composerAttachmentErrorByThread.update { it - key }
        _pendingAttachmentsByThread.update { map ->
            map + (key to (map[key].orEmpty() + placeholder))
        }

        val job = viewModelScope.launch {
            try {
                val committed = PeerClient.uploadAttachment(
                    context = app,
                    hostId = hostId,
                    sharedWorkspaceId = sharedWorkspaceId,
                    uri = uri,
                    purpose = purpose,
                    onMetadata = { name, mime, size ->
                        if (RemoteFileTransfer.currentHostAuthGeneration(hostId) != startAuthGen) return@uploadAttachment
                        _pendingAttachmentsByThread.update { map ->
                            val list = map[key] ?: return@update map
                            if (list.none { it.localId == localId }) return@update map
                            map + (key to list.map { item ->
                                if (item.localId == localId) {
                                    item.copy(
                                        displayName = name,
                                        mimeType = mime,
                                        byteLen = size.coerceAtLeast(item.byteLen),
                                    )
                                } else item
                            })
                        }
                    },
                    onProgress = { uploaded, total ->
                        if (RemoteFileTransfer.currentHostAuthGeneration(hostId) != startAuthGen) return@uploadAttachment
                        _pendingAttachmentsByThread.update { map ->
                            val list = map[key] ?: return@update map
                            if (list.none { it.localId == localId }) return@update map
                            map + (key to list.map { item ->
                                if (item.localId == localId) {
                                    item.copy(
                                        uploadedBytes = uploaded,
                                        byteLen = total.coerceAtLeast(item.byteLen),
                                    )
                                } else item
                            })
                        }
                    },
                )
                if (RemoteFileTransfer.currentHostAuthGeneration(hostId) != startAuthGen) return@launch
                _pendingAttachmentsByThread.update { map ->
                    val list = map[key] ?: return@update map
                    if (list.none { it.localId == localId }) return@update map
                    map + (key to list.map { item ->
                        if (item.localId == localId) {
                            item.copy(
                                displayName = committed.imageAttachment?.displayName
                                    ?: item.displayName,
                                byteLen = committed.byteLen.coerceAtLeast(item.byteLen),
                                uploadedBytes = committed.byteLen.coerceAtLeast(item.byteLen),
                                state = PendingAttachmentUploadState.UPLOADED,
                                errorMessage = null,
                                imageAttachment = committed.imageAttachment,
                                fileAttachment = committed.fileAttachment,
                            )
                        } else item
                    })
                }
            } catch (e: CancellationException) {
                throw e
            } catch (err: Throwable) {
                if (RemoteFileTransfer.currentHostAuthGeneration(hostId) != startAuthGen) return@launch
                val friendly = formatAttachmentUploadError(purpose, err)
                _pendingAttachmentsByThread.update { map ->
                    val list = map[key] ?: return@update map
                    val nextList = list.filterNot { it.localId == localId }
                    if (nextList.isEmpty()) map - key else map + (key to nextList)
                }
                _composerAttachmentErrorByThread.update { it + (key to friendly) }
                showToast(friendly, P4dToastKind.Error)
            } finally {
                attachmentUploadJobs.remove(localId)
            }
        }
        attachmentUploadJobs[localId] = key to job
    }

    private fun formatAttachmentUploadError(purpose: RemoteUploadPurpose, err: Throwable): String {
        val capLabel = if (purpose == RemoteUploadPurpose.IMAGE) "8 MiB" else "16 MiB"
        if (err is PeerBridgeException) {
            return when (err.code) {
                "file_too_large" -> err.message.ifBlank { "${purpose.label}超过 $capLabel 上限" }
                "sha256_mismatch" -> "附件完整性校验（SHA-256）失败，请重试"
                "invalid_image" -> err.message.ifBlank { "图片格式不支持或分辨率超限" }
                "permission_denied" -> "当前主机授权不允许向该工作区上传附件"
                "unknown_method", "method_not_found", "unimplemented" ->
                    "桌面端版本过旧，暂不支持附件上传，请升级桌面端"
                "busy" -> "主机上传队列繁忙，请稍后重试"
                "invalid_payload" -> err.message.ifBlank { "附件内容无效，无法上传" }
                else -> err.message.ifBlank { "${purpose.label}上传失败" }
            }
        }
        return err.message?.takeIf { it.isNotBlank() } ?: "${purpose.label}上传失败"
    }

    /**
     * Enqueues the message (including ready WO-195 attachments) into the current thread's FIFO
     * queue when the thread is `Running`, or sends immediately when idle (`WO-198`).
     *
     * @return `true` when the message was accepted (enqueued or dispatched) and caller should clear attached skills.
     */
    fun sendOrEnqueueMessage(text: String, skills: List<String> = emptyList()): Boolean {
        val current = _threadState.value
        if (current.capabilities?.canSendMessage != true) {
            showToast("当前授权不允许发送消息", P4dToastKind.Warning)
            return false
        }
        val hostId = current.hostId
        val threadId = current.threadId
        val key = ThreadKey(hostId, threadId)
        val pendingList = _pendingAttachmentsByThread.value[key].orEmpty()
        if (pendingList.any { it.isUploading }) {
            showToast("附件正在上传，请稍候完成后发送", P4dToastKind.Warning)
            return false
        }
        val readyAttachments = pendingList.filter { it.isUploaded }
        val cleanText = text.trim()
        val cleanSkills = skills.map { it.trim() }.filter { it.isNotEmpty() }.distinct()
        if (cleanText.isEmpty() && cleanSkills.isEmpty() && readyAttachments.isEmpty()) return false
        if (current.summary?.state?.isRunning == true) {
            val qKey = threadQueueKey(hostId, threadId)
            _messageQueueState.update {
                it.enqueue(qKey, cleanText, cleanSkills, attachments = readyAttachments)
            }
            updateDraft(hostId, threadId, "")
            if (readyAttachments.isNotEmpty()) {
                val queuedIds = readyAttachments.map { it.localId }.toSet()
                _pendingAttachmentsByThread.update { map ->
                    val list = map[key] ?: return@update map
                    val remaining = list.filterNot { it.localId in queuedIds }
                    if (remaining.isEmpty()) map - key else map + (key to remaining)
                }
            }
            _composerAttachmentErrorByThread.update { it - key }
            return true
        }
        if (current.isSending) return false
        val composed = listOf(cleanSkills.joinToString(" "), cleanText)
            .filter { it.isNotBlank() }
            .joinToString(" ")
        sendMessage(composed, expectedDraftText = cleanText)
        return true
    }

    /**
     * Immediately steers a queued message into the running turn (or sends it normally when idle),
     * removing it from the queue and clearing any manual-stop auto-dequeue pause (`WO-198`).
     */
    fun steerQueuedMessage(messageId: String) {
        val current = _threadState.value
        if (current.capabilities?.canSendMessage != true) {
            showToast("当前授权不允许发送消息", P4dToastKind.Warning)
            return
        }
        val isRunning = current.summary?.state?.isRunning == true
        if (isRunning && current.capabilities.canSteer != true) {
            showToast("当前授权不允许插队（Steer）", P4dToastKind.Warning)
            return
        }
        if (current.pendingInteractions.isNotEmpty() || current.summary?.state is ThreadRunState.NeedsAttention) {
            showToast("请先处理当前待审批或待回答项", P4dToastKind.Warning)
            return
        }
        if (current.isSending) return
        val qKey = threadQueueKey(current.hostId, current.threadId)
        val poppedRes = _messageQueueState.value.popForSteer(qKey, messageId)
        val item = poppedRes.popped ?: return
        _messageQueueState.value = poppedRes.state
        dispatchQueuedMessageRpc(
            hostId = current.hostId,
            threadId = current.threadId,
            sharedWorkspaceId = current.sharedWorkspaceId,
            item = item,
            originalIndex = poppedRes.originalIndex,
            steer = isRunning,
            isAutoDequeue = false,
        )
    }

    /** Removes a queued message without sending it (`WO-198`). */
    fun removeQueuedMessage(messageId: String) {
        val current = _threadState.value
        if (current.hostId.isBlank() || current.threadId.isBlank()) return
        val qKey = threadQueueKey(current.hostId, current.threadId)
        _messageQueueState.update { it.remove(qKey, messageId).state }
    }

    /**
     * Removes a queued message and restores its text back into the composer draft, returning the
     * popped message so the screen can restore any attached skills (`WO-198`).
     */
    fun popQueuedMessageForEdit(messageId: String): QueuedMobileMessage? {
        val current = _threadState.value
        if (current.hostId.isBlank() || current.threadId.isBlank()) return null
        val qKey = threadQueueKey(current.hostId, current.threadId)
        val res = _messageQueueState.value.remove(qKey, messageId)
        val popped = res.popped ?: return null
        _messageQueueState.value = res.state
        val draftKey = ThreadKey(current.hostId, current.threadId)
        val existingDraft = _draftsByThread.value[draftKey].orEmpty()
        val mergedDraft = when {
            existingDraft.isBlank() -> popped.text
            popped.text.isBlank() -> existingDraft
            else -> "${popped.text}\n$existingDraft"
        }
        updateDraft(current.hostId, current.threadId, mergedDraft)
        if (popped.attachments.isNotEmpty()) {
            _pendingAttachmentsByThread.update { map ->
                val existing = map[draftKey].orEmpty()
                val existingIds = existing.map { it.localId }.toSet()
                val restored = popped.attachments.filterNot { it.localId in existingIds }
                if (restored.isEmpty()) map else map + (draftKey to (restored + existing))
            }
        }
        return popped
    }

    private fun observeThreadRunStateTransition(
        hostId: String,
        threadId: String,
        sharedWorkspaceId: String?,
        nextState: ThreadRunState,
        allowAutoDequeue: Boolean,
    ) {
        if (hostId.isBlank() || threadId.isBlank()) return
        val qKey = threadQueueKey(hostId, threadId)
        val previous = lastObservedRunStateByThread.put(qKey, nextState)
        if (!allowAutoDequeue) return
        val active = _threadState.value
        if (active.hostId != hostId || active.threadId != threadId || active.isSending) return
        val transition = _messageQueueState.value.onThreadStateTransition(
            threadKey = qKey,
            previousState = previous,
            nextState = nextState,
        )
        val nextItem = transition.popped ?: return
        if (active.capabilities?.canSendMessage != true) {
            _messageQueueState.update { it.pauseAutoDequeue(qKey) }
            showToast("当前授权不允许发送消息，已暂停自动发送", P4dToastKind.Warning)
            return
        }
        _messageQueueState.value = transition.state
        dispatchQueuedMessageRpc(
            hostId = hostId,
            threadId = threadId,
            sharedWorkspaceId = sharedWorkspaceId ?: active.sharedWorkspaceId,
            item = nextItem,
            originalIndex = transition.originalIndex,
            steer = false,
            isAutoDequeue = true,
        )
    }

    private fun dispatchQueuedMessageRpc(
        hostId: String,
        threadId: String,
        sharedWorkspaceId: String?,
        item: QueuedMobileMessage,
        originalIndex: Int,
        steer: Boolean,
        isAutoDequeue: Boolean,
    ) {
        val payload = item.composedPayload()
        val imageAttachments = item.imageAttachments
        val fileAttachments = item.fileAttachments
        if (payload.isEmpty() && imageAttachments.isEmpty() && fileAttachments.isEmpty()) return
        val qKey = threadQueueKey(hostId, threadId)
        val gen = openGenerationCounter.get()
        val startAuthGen = RemoteFileTransfer.currentHostAuthGeneration(hostId)
        _threadState.update { st ->
            if (st.hostId == hostId && st.threadId == threadId) {
                st.copy(isSending = true, errorMessage = null)
            } else st
        }
        viewModelScope.launch {
            runCatching {
                if (steer) {
                    PeerClient.steerMessage(
                        hostId = hostId,
                        threadId = threadId,
                        message = payload,
                        sharedWorkspaceId = sharedWorkspaceId,
                        imageAttachments = imageAttachments,
                        fileAttachments = fileAttachments,
                    )
                } else {
                    PeerClient.sendMessage(
                        hostId = hostId,
                        threadId = threadId,
                        message = payload,
                        sharedWorkspaceId = sharedWorkspaceId,
                        imageAttachments = imageAttachments,
                        fileAttachments = fileAttachments,
                    )
                }
            }.onSuccess {
                if (openGenerationCounter.get() != gen ||
                    RemoteFileTransfer.currentHostAuthGeneration(hostId) != startAuthGen ||
                    _threadState.value.hostId != hostId ||
                    _threadState.value.threadId != threadId
                ) return@onSuccess
                _threadState.update { it.copy(isSending = false) }
            }.onFailure { err ->
                // Restore the message to the queue so it is never lost on network/permission failure.
                _messageQueueState.update {
                    it.reinsert(
                        threadKey = qKey,
                        item = item,
                        index = originalIndex,
                        pauseAutoDequeue = isAutoDequeue,
                    )
                }
                if (openGenerationCounter.get() != gen ||
                    RemoteFileTransfer.currentHostAuthGeneration(hostId) != startAuthGen ||
                    _threadState.value.hostId != hostId ||
                    _threadState.value.threadId != threadId
                ) return@onFailure
                val msg = if (isAutoDequeue) {
                    "排队消息自动发送失败，已放回队列"
                } else {
                    err.message ?: if (steer) "插队发送失败" else "发送失败"
                }
                _threadState.update { it.copy(isSending = false, errorMessage = msg) }
                showToast(msg, P4dToastKind.Error)
            }
        }
    }

    /**
     * Optimistic instant clear + safe failure restore (`WO-206`):
     * Immediately snapshots & clears the composer draft and sent attachments before dispatching
     * the network RPC; on RPC failure, restores them ONLY if the user has not already started
     * typing a new draft (`draftVersionByThread[key] == clearedDraftVersion` and draft is blank).
     */
    fun sendMessage(text: String, expectedDraftText: String = text.trim()) {
        val current = _threadState.value
        if (current.capabilities?.canSendMessage != true) {
            showToast("当前授权不允许发送消息", P4dToastKind.Warning)
            return
        }
        val hostId = current.hostId
        val threadId = current.threadId
        val key = ThreadKey(hostId, threadId)
        val pendingList = _pendingAttachmentsByThread.value[key].orEmpty()
        if (pendingList.any { it.isUploading }) {
            showToast("附件正在上传，请稍候完成后发送", P4dToastKind.Warning)
            return
        }
        val readyAttachments = pendingList.filter { it.isUploaded }
        val imageAttachments = readyAttachments.mapNotNull { it.imageAttachment }
        val fileAttachments = readyAttachments.mapNotNull { it.fileAttachment }

        val trimmed = text.trim()
        if ((trimmed.isEmpty() && imageAttachments.isEmpty() && fileAttachments.isEmpty()) || current.isSending) return
        val gen = openGenerationCounter.get()
        val startAuthGen = RemoteFileTransfer.currentHostAuthGeneration(hostId)

        // Optimistically clear composer draft & sent attachments immediately before RPC roundtrip
        val optimisticClear = OptimisticDraftSendLogic.applyOptimisticClear(
            key = key,
            draftsByThread = _draftsByThread.value,
            currentDraftVersion = draftVersionByThread[key] ?: 0L,
            pendingAttachmentsByThread = _pendingAttachmentsByThread.value,
            sentAttachments = readyAttachments,
            fallbackDraftText = expectedDraftText.ifBlank { trimmed },
        )
        draftVersionByThread[key] = optimisticClear.nextDraftVersion
        _draftsByThread.value = optimisticClear.draftsByThread
        _pendingAttachmentsByThread.value = optimisticClear.pendingAttachmentsByThread
        val snapshot = optimisticClear.snapshot

        _messageQueueState.update { it.clearAutoDequeuePause(threadQueueKey(hostId, threadId)) }
        _composerAttachmentErrorByThread.update { it - key }
        _threadState.update { it.copy(isSending = true, errorMessage = null) }
        viewModelScope.launch {
            runCatching {
                PeerClient.sendMessage(
                    hostId = hostId,
                    threadId = threadId,
                    message = trimmed,
                    sharedWorkspaceId = current.sharedWorkspaceId,
                    imageAttachments = imageAttachments,
                    fileAttachments = fileAttachments,
                )
            }.onSuccess {
                if (openGenerationCounter.get() != gen ||
                    RemoteFileTransfer.currentHostAuthGeneration(hostId) != startAuthGen ||
                    _threadState.value.hostId != hostId ||
                    _threadState.value.threadId != threadId
                ) return@onSuccess
                _threadState.update { it.copy(isSending = false) }
            }.onFailure { err ->
                if (RemoteFileTransfer.currentHostAuthGeneration(hostId) == startAuthGen) {
                    val restored = OptimisticDraftSendLogic.restoreOnSendFailure(
                        key = key,
                        snapshot = snapshot,
                        draftsByThread = _draftsByThread.value,
                        currentDraftVersion = draftVersionByThread[key] ?: 0L,
                        pendingAttachmentsByThread = _pendingAttachmentsByThread.value,
                    )
                    draftVersionByThread[key] = restored.nextDraftVersion
                    _draftsByThread.value = restored.draftsByThread
                    _pendingAttachmentsByThread.value = restored.pendingAttachmentsByThread
                }
                val errMsg = err.message?.takeIf { it.isNotBlank() } ?: "发送失败"
                if (openGenerationCounter.get() != gen ||
                    RemoteFileTransfer.currentHostAuthGeneration(hostId) != startAuthGen ||
                    _threadState.value.hostId != hostId ||
                    _threadState.value.threadId != threadId
                ) {
                    showToast(errMsg, P4dToastKind.Error)
                    return@onFailure
                }
                _threadState.update {
                    it.copy(isSending = false, errorMessage = errMsg)
                }
                showToast(errMsg, P4dToastKind.Error)
            }
        }
    }

    fun stopCurrentThread() {
        val current = _threadState.value
        if (current.capabilities?.canStop != true) {
            showToast("当前授权不允许停止会话", P4dToastKind.Warning)
            return
        }
        val gen = openGenerationCounter.get()
        val hostId = current.hostId
        val threadId = current.threadId
        val startAuthGen = RemoteFileTransfer.currentHostAuthGeneration(hostId)
        // WO-198: Pause auto-dequeue immediately on manual stop so queued items never fire on settle.
        _messageQueueState.update { it.pauseAutoDequeue(threadQueueKey(hostId, threadId)) }
        viewModelScope.launch {
            runCatching {
                PeerClient.stopThread(
                    hostId = hostId,
                    threadId = threadId,
                    sharedWorkspaceId = current.sharedWorkspaceId,
                )
            }.onFailure { err ->
                if (openGenerationCounter.get() != gen ||
                    RemoteFileTransfer.currentHostAuthGeneration(hostId) != startAuthGen ||
                    _threadState.value.threadId != threadId
                ) return@onFailure
                _threadState.update { it.copy(errorMessage = err.message ?: "停止失败") }
            }
        }
    }

    fun updateThreadConfig(modelId: String?, thinkingLevel: String?) {
        val current = _threadState.value
        if (current.capabilities?.canChangeConfig != true) {
            showToast("当前授权不允许切换模型或思考强度", P4dToastKind.Warning)
            return
        }
        val gen = openGenerationCounter.get()
        val hostId = current.hostId
        val threadId = current.threadId
        val startAuthGen = RemoteFileTransfer.currentHostAuthGeneration(hostId)
        viewModelScope.launch {
            runCatching {
                PeerClient.updateThreadConfig(
                    hostId = hostId,
                    threadId = threadId,
                    sharedWorkspaceId = current.sharedWorkspaceId,
                    modelId = modelId,
                    thinkingLevel = thinkingLevel,
                )
            }.onSuccess { res ->
                if (openGenerationCounter.get() != gen ||
                    RemoteFileTransfer.currentHostAuthGeneration(hostId) != startAuthGen ||
                    _threadState.value.hostId != hostId ||
                    _threadState.value.threadId != threadId
                ) {
                    return@onSuccess
                }
                _threadState.update { st ->
                    st.copy(
                        summary = st.summary?.copy(
                            modelId = res.modelId ?: st.summary.modelId,
                            thinkingLevel = res.thinkingLevel ?: st.summary.thinkingLevel,
                        )
                    )
                }
            }.onFailure { err ->
                if (openGenerationCounter.get() != gen ||
                    RemoteFileTransfer.currentHostAuthGeneration(hostId) != startAuthGen ||
                    _threadState.value.threadId != threadId
                ) return@onFailure
                _threadState.update { it.copy(errorMessage = err.message ?: "更新配置失败") }
            }
        }
    }

    fun resolveApproval(interactionId: String, approved: Boolean, forSession: Boolean = false) {
        val current = _threadState.value
        if (current.capabilities?.canApprove != true) {
            showToast("当前授权不允许审批操作", P4dToastKind.Warning)
            return
        }
        val gen = openGenerationCounter.get()
        val hostId = current.hostId
        val threadId = current.threadId
        val startAuthGen = RemoteFileTransfer.currentHostAuthGeneration(hostId)
        val resolveStartNotifVersion = P4dNotificationHelper.currentNotificationVersion()
        _threadState.update { it.copy(isResolvingInteractionId = interactionId, errorMessage = null) }
        val note = if (approved && forSession) "__workbench_approve_for_session__" else null
        viewModelScope.launch {
            runCatching {
                PeerClient.resolveApproval(
                    hostId = hostId,
                    threadId = threadId,
                    interactionId = interactionId,
                    approved = approved,
                    note = note,
                    sharedWorkspaceId = current.sharedWorkspaceId,
                )
            }.onSuccess { res ->
                if (openGenerationCounter.get() != gen ||
                    RemoteFileTransfer.currentHostAuthGeneration(hostId) != startAuthGen ||
                    _threadState.value.hostId != hostId ||
                    _threadState.value.threadId != threadId
                ) {
                    return@onSuccess
                }
                val authoritativeLabel = res.resolutionLabel
                val displayLabel = when {
                    res.alreadyResolved -> authoritativeLabel?.let { "已在其他端处理（$it）" } ?: "已在其他端处理"
                    approved && forSession -> authoritativeLabel ?: "已批准（本会话生效）"
                    approved -> authoritativeLabel ?: "已批准"
                    else -> authoritativeLabel ?: "已拒绝"
                }
                applyInteractionResolutionLocal(
                    interactionId = interactionId,
                    label = displayLabel,
                    nextState = res.state,
                    pending = res.pendingInteractions,
                    maxFallbackVersionToCancel = resolveStartNotifVersion,
                )
                val toastText = if (res.alreadyResolved) {
                    authoritativeLabel?.let { "该审批已在其他端处理：$it" } ?: "该审批已在其他端处理"
                } else if (approved) {
                    "已批准操作"
                } else {
                    "已拒绝操作"
                }
                showToast(toastText, if (res.alreadyResolved) P4dToastKind.Information else P4dToastKind.Success)
            }.onFailure { err ->
                if (openGenerationCounter.get() != gen ||
                    RemoteFileTransfer.currentHostAuthGeneration(hostId) != startAuthGen ||
                    _threadState.value.threadId != threadId
                ) return@onFailure
                _threadState.update {
                    it.copy(isResolvingInteractionId = null, errorMessage = err.message ?: "审批提交失败")
                }
            }
        }
    }

    fun resolveSingleQuestion(
        interactionId: String,
        selectedOptions: List<String>,
        freeText: String?,
        cancel: Boolean = false,
    ) {
        val current = _threadState.value
        if (current.capabilities?.canAnswerQuestion != true) {
            showToast("当前授权不允许回答提问", P4dToastKind.Warning)
            return
        }
        val gen = openGenerationCounter.get()
        val hostId = current.hostId
        val threadId = current.threadId
        val startAuthGen = RemoteFileTransfer.currentHostAuthGeneration(hostId)
        val resolveStartNotifVersion = P4dNotificationHelper.currentNotificationVersion()
        _threadState.update { it.copy(isResolvingInteractionId = interactionId, errorMessage = null) }
        viewModelScope.launch {
            runCatching {
                PeerClient.resolveQuestion(
                    hostId = hostId,
                    threadId = threadId,
                    interactionId = interactionId,
                    selectedOptions = selectedOptions,
                    freeText = freeText,
                    cancel = cancel,
                    sharedWorkspaceId = current.sharedWorkspaceId,
                )
            }.onSuccess { res ->
                if (openGenerationCounter.get() != gen ||
                    RemoteFileTransfer.currentHostAuthGeneration(hostId) != startAuthGen ||
                    _threadState.value.hostId != hostId ||
                    _threadState.value.threadId != threadId
                ) {
                    return@onSuccess
                }
                val authoritativeLabel = res.resolutionLabel
                val displayLabel = when {
                    res.alreadyResolved -> authoritativeLabel?.let { "已在其他端处理（$it）" } ?: "已在其他端处理"
                    cancel -> authoritativeLabel ?: "已取消"
                    else -> authoritativeLabel ?: "已提交回答"
                }
                applyInteractionResolutionLocal(
                    interactionId = interactionId,
                    label = displayLabel,
                    nextState = res.state,
                    pending = res.pendingInteractions,
                    maxFallbackVersionToCancel = resolveStartNotifVersion,
                )
                val toastText = if (res.alreadyResolved) {
                    authoritativeLabel?.let { "该提问已在其他端处理：$it" } ?: "该提问已在其他端处理"
                } else if (cancel) {
                    "已取消提问"
                } else {
                    "已提交回答"
                }
                showToast(toastText, if (res.alreadyResolved) P4dToastKind.Information else P4dToastKind.Success)
            }.onFailure { err ->
                if (openGenerationCounter.get() != gen ||
                    RemoteFileTransfer.currentHostAuthGeneration(hostId) != startAuthGen ||
                    _threadState.value.threadId != threadId
                ) return@onFailure
                _threadState.update {
                    it.copy(isResolvingInteractionId = null, errorMessage = err.message ?: "提交回答失败")
                }
            }
        }
    }

    fun resolveMultiQuestion(
        interactionId: String,
        answers: List<Triple<String, List<String>, String?>>,
        cancel: Boolean = false,
    ) {
        val current = _threadState.value
        if (current.capabilities?.canAnswerQuestion != true) {
            showToast("当前授权不允许回答提问", P4dToastKind.Warning)
            return
        }
        val gen = openGenerationCounter.get()
        val hostId = current.hostId
        val threadId = current.threadId
        val startAuthGen = RemoteFileTransfer.currentHostAuthGeneration(hostId)
        val resolveStartNotifVersion = P4dNotificationHelper.currentNotificationVersion()
        _threadState.update { it.copy(isResolvingInteractionId = interactionId, errorMessage = null) }
        viewModelScope.launch {
            runCatching {
                PeerClient.resolveMultiQuestion(
                    hostId = hostId,
                    threadId = threadId,
                    interactionId = interactionId,
                    answers = answers,
                    cancel = cancel,
                    sharedWorkspaceId = current.sharedWorkspaceId,
                )
            }.onSuccess { res ->
                if (openGenerationCounter.get() != gen ||
                    RemoteFileTransfer.currentHostAuthGeneration(hostId) != startAuthGen ||
                    _threadState.value.hostId != hostId ||
                    _threadState.value.threadId != threadId
                ) {
                    return@onSuccess
                }
                val authoritativeLabel = res.resolutionLabel
                val displayLabel = when {
                    res.alreadyResolved -> authoritativeLabel?.let { "已在其他端处理（$it）" } ?: "已在其他端处理"
                    cancel -> authoritativeLabel ?: "已取消"
                    else -> authoritativeLabel ?: "已提交回答"
                }
                applyInteractionResolutionLocal(
                    interactionId = interactionId,
                    label = displayLabel,
                    nextState = res.state,
                    pending = res.pendingInteractions,
                    maxFallbackVersionToCancel = resolveStartNotifVersion,
                )
                val toastText = if (res.alreadyResolved) {
                    authoritativeLabel?.let { "该提问已在其他端处理：$it" } ?: "该提问已在其他端处理"
                } else if (cancel) {
                    "已跳过提问"
                } else {
                    "已提交全部回答"
                }
                showToast(toastText, if (res.alreadyResolved) P4dToastKind.Information else P4dToastKind.Success)
            }.onFailure { err ->
                if (openGenerationCounter.get() != gen ||
                    RemoteFileTransfer.currentHostAuthGeneration(hostId) != startAuthGen ||
                    _threadState.value.threadId != threadId
                ) return@onFailure
                _threadState.update {
                    it.copy(isResolvingInteractionId = null, errorMessage = err.message ?: "提交回答失败")
                }
            }
        }
    }

    private fun applyInteractionResolutionLocal(
        interactionId: String,
        label: String,
        nextState: ThreadRunState,
        pending: List<PendingInteractionRef>,
        maxFallbackVersionToCancel: Long,
    ) {
        val key = transcriptBySeq.entries.lastOrNull {
            val item = it.value.item
            item is TranscriptItem.Interaction && item.card.id == interactionId
        }?.key
        if (key != null) {
            val existing = transcriptBySeq[key]!!
            val inter = existing.item as TranscriptItem.Interaction
            transcriptBySeq[key] = existing.copy(
                item = inter.copy(card = inter.card.copy(resolutionLabel = label))
            )
        }
        _threadState.update { st ->
            st.copy(
                summary = st.summary?.copy(state = nextState, pendingInteractionCount = pending.size),
                items = transcriptBySeq.values.toList(),
                pendingInteractions = pending,
                isResolvingInteractionId = null,
            )
        }
        val activeForQueue = _threadState.value
        if (activeForQueue.hostId.isNotBlank() && activeForQueue.threadId.isNotBlank()) {
            observeThreadRunStateTransition(
                hostId = activeForQueue.hostId,
                threadId = activeForQueue.threadId,
                sharedWorkspaceId = activeForQueue.sharedWorkspaceId,
                nextState = nextState,
                allowAutoDequeue = pending.isEmpty(),
            )
        }
        // P1-R6-03 / P1-R7-04: Cancel ONLY the resolved `interactionId` by exact identity, and
        // cancel `2001` fallback ONLY if its posted version <= `maxFallbackVersionToCancel`!
        val active = _threadState.value
        if (active.hostId.isNotBlank() && active.threadId.isNotBlank()) {
            if (interactionId.isNotBlank()) {
                P4dNotificationHelper.cancelNotificationIfMatchingInteraction(
                    context = app,
                    hostId = active.hostId,
                    threadId = active.threadId,
                    interactionId = interactionId,
                )
            }
            if (pending.isEmpty()) {
                P4dNotificationHelper.cancelFallbackNotification(
                    context = app,
                    hostId = active.hostId,
                    threadId = active.threadId,
                    maxVersionToCancel = maxFallbackVersionToCancel,
                )
            }
        }
    }

    private fun refreshPendingContextProposals(
        hostId: String,
        threadId: String,
        sharedWorkspaceId: String?,
        expectedOpenGen: Long,
        capabilities: RemoteCapabilities?,
    ) {
        if (capabilities?.supportsContextProposals != true) return
        if (hostId.isBlank() || threadId.isBlank()) return
        val reqGen = contextProposalsReqGen.incrementAndGet()
        val startAuthGen = RemoteFileTransfer.currentHostAuthGeneration(hostId)
        contextProposalsJob?.cancel()
        contextProposalsJob = viewModelScope.launch {
            runCatching {
                PeerClient.listContextProposals(
                    hostId = hostId,
                    threadId = threadId,
                    sharedWorkspaceId = sharedWorkspaceId,
                )
            }.onSuccess { res ->
                if (openGenerationCounter.get() != expectedOpenGen ||
                    contextProposalsReqGen.get() != reqGen ||
                    RemoteFileTransfer.currentHostAuthGeneration(hostId) != startAuthGen ||
                    _threadState.value.hostId != hostId ||
                    _threadState.value.threadId != threadId
                ) {
                    return@onSuccess
                }
                _threadState.update { st ->
                    if (st.hostId == hostId && st.threadId == threadId) {
                        st.copy(pendingContextProposals = res.pendingProposals)
                    } else st
                }
            }.onFailure {
                // Best-effort refresh; gracefully no-op on old hosts or transient failure
            }
        }
    }

    fun resolveContextProposalApproveFact(
        proposalId: String,
        scope: ContextFactScope,
        topicKey: String,
        factKind: ContextFactKind,
        content: String,
    ) {
        val current = _threadState.value
        if (current.capabilities?.canApprove != true) {
            showToast("当前授权不允许审批操作", P4dToastKind.Warning)
            return
        }
        val cleanContent = content.trim()
        if (cleanContent.isEmpty()) {
            showToast("固定事实内容不能为空", P4dToastKind.Warning)
            return
        }
        val gen = openGenerationCounter.get()
        val hostId = current.hostId
        val threadId = current.threadId
        val startAuthGen = RemoteFileTransfer.currentHostAuthGeneration(hostId)
        _threadState.update { it.copy(isResolvingProposalId = proposalId, errorMessage = null) }
        viewModelScope.launch {
            runCatching {
                PeerClient.resolveContextProposalApproveFact(
                    hostId = hostId,
                    threadId = threadId,
                    proposalId = proposalId,
                    scope = scope,
                    topicKey = topicKey,
                    factKind = factKind,
                    content = cleanContent,
                    sharedWorkspaceId = current.sharedWorkspaceId,
                )
            }.onSuccess { res ->
                if (openGenerationCounter.get() != gen ||
                    RemoteFileTransfer.currentHostAuthGeneration(hostId) != startAuthGen ||
                    _threadState.value.hostId != hostId ||
                    _threadState.value.threadId != threadId
                ) {
                    return@onSuccess
                }
                _threadState.update { st ->
                    st.copy(
                        pendingContextProposals = res.pendingProposals,
                        isResolvingProposalId = null,
                    )
                }
                if (res.alreadyResolved) {
                    showToast("该提案已在其他端处理", P4dToastKind.Information)
                } else {
                    showToast("已批准保留为${scope.label}固定事实", P4dToastKind.Success)
                }
            }.onFailure { err ->
                if (openGenerationCounter.get() != gen ||
                    RemoteFileTransfer.currentHostAuthGeneration(hostId) != startAuthGen ||
                    _threadState.value.threadId != threadId
                ) return@onFailure
                _threadState.update { it.copy(isResolvingProposalId = null) }
                showToast(err.message ?: "批准提案失败", P4dToastKind.Warning)
            }
        }
    }

    fun resolveContextProposalApproveCredentialGuide(
        proposalId: String,
        alias: String,
        purpose: String,
        allowedActions: List<String>,
        usageHint: String,
        requireApproval: Boolean,
    ) {
        val current = _threadState.value
        if (current.capabilities?.canApprove != true) {
            showToast("当前授权不允许审批操作", P4dToastKind.Warning)
            return
        }
        val cleanPurpose = purpose.trim()
        if (cleanPurpose.isEmpty()) {
            showToast("凭证用途不能为空", P4dToastKind.Warning)
            return
        }
        val gen = openGenerationCounter.get()
        val hostId = current.hostId
        val threadId = current.threadId
        val startAuthGen = RemoteFileTransfer.currentHostAuthGeneration(hostId)
        _threadState.update { it.copy(isResolvingProposalId = proposalId, errorMessage = null) }
        viewModelScope.launch {
            runCatching {
                PeerClient.resolveContextProposalApproveCredentialGuide(
                    hostId = hostId,
                    threadId = threadId,
                    proposalId = proposalId,
                    alias = alias.trim(),
                    purpose = cleanPurpose,
                    allowedActions = allowedActions,
                    usageHint = usageHint.trim(),
                    requireApproval = requireApproval,
                    sharedWorkspaceId = current.sharedWorkspaceId,
                )
            }.onSuccess { res ->
                if (openGenerationCounter.get() != gen ||
                    RemoteFileTransfer.currentHostAuthGeneration(hostId) != startAuthGen ||
                    _threadState.value.hostId != hostId ||
                    _threadState.value.threadId != threadId
                ) {
                    return@onSuccess
                }
                _threadState.update { st ->
                    st.copy(
                        pendingContextProposals = res.pendingProposals,
                        isResolvingProposalId = null,
                    )
                }
                if (res.alreadyResolved) {
                    showToast("该提案已在其他端处理", P4dToastKind.Information)
                } else {
                    showToast("已批准保留凭证指引「$alias」", P4dToastKind.Success)
                }
            }.onFailure { err ->
                if (openGenerationCounter.get() != gen ||
                    RemoteFileTransfer.currentHostAuthGeneration(hostId) != startAuthGen ||
                    _threadState.value.threadId != threadId
                ) return@onFailure
                _threadState.update { it.copy(isResolvingProposalId = null) }
                showToast(err.message ?: "批准凭证指引失败", P4dToastKind.Warning)
            }
        }
    }

    fun resolveContextProposalIgnore(proposalId: String) {
        val current = _threadState.value
        if (current.capabilities?.canApprove != true) {
            showToast("当前授权不允许审批操作", P4dToastKind.Warning)
            return
        }
        val gen = openGenerationCounter.get()
        val hostId = current.hostId
        val threadId = current.threadId
        val startAuthGen = RemoteFileTransfer.currentHostAuthGeneration(hostId)
        _threadState.update { it.copy(isResolvingProposalId = proposalId, errorMessage = null) }
        viewModelScope.launch {
            runCatching {
                PeerClient.resolveContextProposalIgnore(
                    hostId = hostId,
                    threadId = threadId,
                    proposalId = proposalId,
                    sharedWorkspaceId = current.sharedWorkspaceId,
                )
            }.onSuccess { res ->
                if (openGenerationCounter.get() != gen ||
                    RemoteFileTransfer.currentHostAuthGeneration(hostId) != startAuthGen ||
                    _threadState.value.hostId != hostId ||
                    _threadState.value.threadId != threadId
                ) {
                    return@onSuccess
                }
                _threadState.update { st ->
                    st.copy(
                        pendingContextProposals = res.pendingProposals,
                        isResolvingProposalId = null,
                    )
                }
                if (res.alreadyResolved) {
                    showToast("该提案已在其他端处理", P4dToastKind.Information)
                } else {
                    showToast("已忽略该提案", P4dToastKind.Information)
                }
            }.onFailure { err ->
                if (openGenerationCounter.get() != gen ||
                    RemoteFileTransfer.currentHostAuthGeneration(hostId) != startAuthGen ||
                    _threadState.value.threadId != threadId
                ) return@onFailure
                _threadState.update { it.copy(isResolvingProposalId = null) }
                showToast(err.message ?: "忽略提案失败", P4dToastKind.Warning)
            }
        }
    }

    // -----------------------------------------------------------------------
    // WO-209: Full-Stack Mobile Message Pinning & Top Pinned Capsule Sync
    // -----------------------------------------------------------------------

    private fun refreshPinnedOutputs(
        hostId: String,
        threadId: String,
        sharedWorkspaceId: String?,
        expectedOpenGen: Long,
        capabilities: RemoteCapabilities?,
    ) {
        if (capabilities?.supportsPinnedOutputs != true) return
        if (hostId.isBlank() || threadId.isBlank()) return
        val reqGen = pinnedOutputsReqGen.incrementAndGet()
        val startAuthGen = RemoteFileTransfer.currentHostAuthGeneration(hostId)
        val startEventSeq = pinnedOutputsEventSeq.get()
        pinnedOutputsJob?.cancel()
        pinnedOutputsJob = viewModelScope.launch {
            runCatching {
                PeerClient.listPinnedOutputs(
                    hostId = hostId,
                    threadId = threadId,
                    sharedWorkspaceId = sharedWorkspaceId,
                )
            }.onSuccess { res ->
                if (openGenerationCounter.get() != expectedOpenGen ||
                    pinnedOutputsReqGen.get() != reqGen ||
                    pinnedOutputsEventSeq.get() != startEventSeq ||
                    RemoteFileTransfer.currentHostAuthGeneration(hostId) != startAuthGen ||
                    _threadState.value.hostId != hostId ||
                    _threadState.value.threadId != threadId
                ) {
                    return@onSuccess
                }
                _threadState.update { st ->
                    if (st.hostId == hostId && st.threadId == threadId) {
                        st.copy(pinnedOutputs = res.pinnedOutputs)
                    } else st
                }
            }.onFailure {
                // Best-effort refresh; gracefully no-op on old hosts or transient failure
            }
        }
    }

    fun pinMessage(itemId: String, itemSeq: Long, previewText: String) {
        val current = _threadState.value
        val caps = current.capabilities
        if (caps?.supportsPinnedOutputs != true) {
            showToast("当前主机版本暂不支持消息置顶", P4dToastKind.Warning)
            return
        }
        if (!caps.canSendMessage) {
            showToast("当前授权不允许置顶操作", P4dToastKind.Warning)
            return
        }
        val trimmedId = itemId.trim()
        if (trimmedId.isEmpty() || itemSeq <= 0L || itemSeq >= PROVISIONAL_REMOTE_ITEM_SEQ_BASE) {
            showToast("消息尚未完成持久化，请稍后再试", P4dToastKind.Warning)
            return
        }
        val gen = openGenerationCounter.get()
        val hostId = current.hostId
        val threadId = current.threadId
        val startAuthGen = RemoteFileTransfer.currentHostAuthGeneration(hostId)
        val startEventSeq = pinnedOutputsEventSeq.get()
        _threadState.update { it.copy(isUpdatingPin = true) }
        viewModelScope.launch {
            runCatching {
                PeerClient.pinOutput(
                    hostId = hostId,
                    threadId = threadId,
                    itemId = trimmedId,
                    itemSeq = itemSeq,
                    previewText = previewText,
                    sharedWorkspaceId = current.sharedWorkspaceId,
                )
            }.onSuccess { res ->
                if (openGenerationCounter.get() != gen ||
                    RemoteFileTransfer.currentHostAuthGeneration(hostId) != startAuthGen ||
                    _threadState.value.hostId != hostId ||
                    _threadState.value.threadId != threadId
                ) {
                    return@onSuccess
                }
                val applyPinnedOutputs = pinnedOutputsEventSeq.get() == startEventSeq
                _threadState.update {
                    it.copy(
                        pinnedOutputs = if (applyPinnedOutputs) res.pinnedOutputs else it.pinnedOutputs,
                        isUpdatingPin = false,
                    )
                }
                showToast("已置顶消息", P4dToastKind.Success)
            }.onFailure { err ->
                if (openGenerationCounter.get() != gen ||
                    RemoteFileTransfer.currentHostAuthGeneration(hostId) != startAuthGen ||
                    _threadState.value.hostId != hostId ||
                    _threadState.value.threadId != threadId
                ) {
                    return@onFailure
                }
                _threadState.update { it.copy(isUpdatingPin = false) }
                showToast(err.message ?: "置顶消息失败", P4dToastKind.Warning)
            }
        }
    }

    fun unpinMessage(itemId: String) {
        val current = _threadState.value
        val caps = current.capabilities
        if (caps?.supportsPinnedOutputs != true) return
        if (!caps.canSendMessage) {
            showToast("当前授权不允许置顶操作", P4dToastKind.Warning)
            return
        }
        val trimmedId = itemId.trim()
        if (trimmedId.isEmpty()) return
        val gen = openGenerationCounter.get()
        val hostId = current.hostId
        val threadId = current.threadId
        val startAuthGen = RemoteFileTransfer.currentHostAuthGeneration(hostId)
        val startEventSeq = pinnedOutputsEventSeq.get()
        _threadState.update { it.copy(isUpdatingPin = true) }
        viewModelScope.launch {
            runCatching {
                PeerClient.unpinOutput(
                    hostId = hostId,
                    threadId = threadId,
                    itemId = trimmedId,
                    sharedWorkspaceId = current.sharedWorkspaceId,
                )
            }.onSuccess { res ->
                if (openGenerationCounter.get() != gen ||
                    RemoteFileTransfer.currentHostAuthGeneration(hostId) != startAuthGen ||
                    _threadState.value.hostId != hostId ||
                    _threadState.value.threadId != threadId
                ) {
                    return@onSuccess
                }
                val applyPinnedOutputs = pinnedOutputsEventSeq.get() == startEventSeq
                _threadState.update {
                    it.copy(
                        pinnedOutputs = if (applyPinnedOutputs) res.pinnedOutputs else it.pinnedOutputs,
                        isUpdatingPin = false,
                    )
                }
                showToast("已取消置顶", P4dToastKind.Information)
            }.onFailure { err ->
                if (openGenerationCounter.get() != gen ||
                    RemoteFileTransfer.currentHostAuthGeneration(hostId) != startAuthGen ||
                    _threadState.value.hostId != hostId ||
                    _threadState.value.threadId != threadId
                ) {
                    return@onFailure
                }
                _threadState.update { it.copy(isUpdatingPin = false) }
                showToast(err.message ?: "取消置顶失败", P4dToastKind.Warning)
            }
        }
    }

    fun togglePinMessage(
        itemId: String,
        itemSeq: Long,
        rawContent: String,
        fallbackPreview: String = "AI 回复",
    ) {
        val current = _threadState.value
        when (val action = nextPinToggleAction(current.pinnedOutputs, itemId, itemSeq, rawContent, fallbackPreview)) {
            is PinToggleAction.Pin -> pinMessage(action.itemId, action.itemSeq, action.previewText)
            is PinToggleAction.Unpin -> unpinMessage(action.itemId)
        }
    }

    fun clearPinnedOutputs() {
        val current = _threadState.value
        val caps = current.capabilities
        if (caps?.supportsPinnedOutputs != true) return
        if (!caps.canSendMessage) {
            showToast("当前授权不允许置顶操作", P4dToastKind.Warning)
            return
        }
        val gen = openGenerationCounter.get()
        val hostId = current.hostId
        val threadId = current.threadId
        val startAuthGen = RemoteFileTransfer.currentHostAuthGeneration(hostId)
        val startEventSeq = pinnedOutputsEventSeq.get()
        _threadState.update { it.copy(isUpdatingPin = true) }
        viewModelScope.launch {
            runCatching {
                PeerClient.clearPinnedOutputs(
                    hostId = hostId,
                    threadId = threadId,
                    sharedWorkspaceId = current.sharedWorkspaceId,
                )
            }.onSuccess { res ->
                if (openGenerationCounter.get() != gen ||
                    RemoteFileTransfer.currentHostAuthGeneration(hostId) != startAuthGen ||
                    _threadState.value.hostId != hostId ||
                    _threadState.value.threadId != threadId
                ) {
                    return@onSuccess
                }
                val applyPinnedOutputs = pinnedOutputsEventSeq.get() == startEventSeq
                _threadState.update {
                    it.copy(
                        pinnedOutputs = if (applyPinnedOutputs) res.pinnedOutputs else it.pinnedOutputs,
                        isUpdatingPin = false,
                    )
                }
                showToast("已清空置顶", P4dToastKind.Information)
            }.onFailure { err ->
                if (openGenerationCounter.get() != gen ||
                    RemoteFileTransfer.currentHostAuthGeneration(hostId) != startAuthGen ||
                    _threadState.value.hostId != hostId ||
                    _threadState.value.threadId != threadId
                ) {
                    return@onFailure
                }
                _threadState.update { it.copy(isUpdatingPin = false) }
                showToast(err.message ?: "清空置顶失败", P4dToastKind.Warning)
            }
        }
    }

    fun jumpToPinnedOutput(output: RemotePinnedOutput) {
        val detail = _threadState.value
        if (detail.hostId.isBlank() || detail.threadId.isBlank()) return
        val expectedGen = openGenerationCounter.get()
        val startAuthGen = RemoteFileTransfer.currentHostAuthGeneration(detail.hostId)

        fun findLoadedSeq(): Long? {
            if (output.itemId.isNotBlank()) {
                transcriptBySeq.entries.firstOrNull { it.value.item.id == output.itemId }?.let { return it.key }
            }
            if (output.itemSeq > 0L && transcriptBySeq.containsKey(output.itemSeq)) {
                return output.itemSeq
            }
            return null
        }

        findLoadedSeq()?.let { loadedSeq ->
            val reqId = pinnedJumpRequestCounter.incrementAndGet()
            _threadState.update {
                it.copy(
                    pinnedJumpTargetSeq = loadedSeq,
                    pinnedJumpHighlightItemId = output.itemId.ifBlank { null },
                    pinnedJumpRequestId = reqId,
                )
            }
            return
        }

        if (!detail.hasMoreHistory) {
            showToast("该置顶消息不在当前历史记录中", P4dToastKind.Information)
            return
        }

        locatePinnedOutputJob?.cancel()
        locatePinnedOutputJob = viewModelScope.launch {
            var hasMore = _threadState.value.hasMoreHistory
            var pages = 0
            _threadState.update { it.copy(isLocatingPinnedOutput = true) }
            try {
                while (hasMore && pages < MAX_ANCHOR_RESTORE_PAGES) {
                    if (openGenerationCounter.get() != expectedGen ||
                        RemoteFileTransfer.currentHostAuthGeneration(detail.hostId) != startAuthGen
                    ) return@launch
                    val earliest = transcriptBySeq.firstRealSeqOrNull() ?: break
                    if (output.itemSeq in 1L..Long.MAX_VALUE && earliest <= output.itemSeq && findLoadedSeq() == null) {
                        break
                    }
                    val page = try {
                        PeerClient.loadTranscriptSnapshot(
                            hostId = detail.hostId,
                            threadId = detail.threadId,
                            sharedWorkspaceId = detail.sharedWorkspaceId,
                            beforeSeq = earliest,
                            limit = 50,
                        )
                    } catch (e: CancellationException) {
                        throw e
                    } catch (_: Throwable) {
                        break
                    }
                    if (openGenerationCounter.get() != expectedGen ||
                        RemoteFileTransfer.currentHostAuthGeneration(detail.hostId) != startAuthGen
                    ) return@launch
                    if (page.items.isEmpty()) break
                    page.items.forEach { transcriptBySeq.putRealTranscriptItem(it) }
                    hasMore = page.hasMore
                    _threadState.update {
                        it.copy(
                            items = transcriptBySeq.values.toList(),
                            hasMoreHistory = hasMore,
                        )
                    }
                    findLoadedSeq()?.let { foundSeq ->
                        val reqId = pinnedJumpRequestCounter.incrementAndGet()
                        _threadState.update {
                            it.copy(
                                pinnedJumpTargetSeq = foundSeq,
                                pinnedJumpHighlightItemId = output.itemId.ifBlank { null },
                                pinnedJumpRequestId = reqId,
                            )
                        }
                        return@launch
                    }
                    pages++
                }
                if (openGenerationCounter.get() != expectedGen ||
                    RemoteFileTransfer.currentHostAuthGeneration(detail.hostId) != startAuthGen
                ) return@launch
                val found = findLoadedSeq()
                if (found != null) {
                    val reqId = pinnedJumpRequestCounter.incrementAndGet()
                    _threadState.update {
                        it.copy(
                            pinnedJumpTargetSeq = found,
                            pinnedJumpHighlightItemId = output.itemId.ifBlank { null },
                            pinnedJumpRequestId = reqId,
                        )
                    }
                } else if (hasMore) {
                    showToast("该置顶消息位于更早历史中，请再次点击继续加载", P4dToastKind.Information)
                } else {
                    showToast("该置顶消息不在当前历史记录中", P4dToastKind.Information)
                }
            } finally {
                if (openGenerationCounter.get() == expectedGen) {
                    _threadState.update { it.copy(isLocatingPinnedOutput = false) }
                }
            }
        }
    }

    fun clearPinnedJumpTarget() {
        _threadState.update { it.copy(pinnedJumpTargetSeq = null) }
    }

    fun clearPinnedJumpHighlight() {
        _threadState.update { it.copy(pinnedJumpHighlightItemId = null) }
    }

    // -----------------------------------------------------------------------
    // Read-only Files, Changes Drawer & Native 4-Format File Viewer
    // (`P1-R2-01`, `P1-R2-09`, `P1-R2-11`, `P2-R2-02`, `P2-R2-04`)
    // -----------------------------------------------------------------------

    fun openFilesDrawer() {
        val caps = _threadState.value.capabilities
        if (caps?.canReadFiles == true) {
            loadFilesDir("")
        }
        if (caps?.canReadDiff == true) {
            loadThreadChanges()
        }
    }

    fun loadFilesDir(relPath: String) {
        val current = _threadState.value
        if (current.capabilities?.canReadFiles != true) return
        val wsId = current.sharedWorkspaceId ?: current.summary?.sharedWorkspaceId ?: return
        val expectedGen = filesGen.get()
        val expectedOpenGen = openGenerationCounter.get()
        val reqGen = filesDirReqGen.incrementAndGet()
        filesDirJob?.cancel()
        _filesState.update {
            it.copy(currentPath = relPath, isLoadingDir = true, errorMessage = null)
        }
        filesDirJob = viewModelScope.launch {
            try {
                val res = PeerClient.listDir(
                    hostId = current.hostId,
                    sharedWorkspaceId = wsId,
                    relPath = relPath.takeIf { it.isNotBlank() },
                )
                if (filesGen.get() != expectedGen ||
                    openGenerationCounter.get() != expectedOpenGen ||
                    filesDirReqGen.get() != reqGen
                ) return@launch
                _filesState.update {
                    it.copy(
                        currentPath = res.relativePath,
                        entries = res.entries,
                        isLoadingDir = false,
                        errorMessage = null,
                    )
                }
            } catch (e: CancellationException) {
                throw e
            } catch (err: Throwable) {
                if (filesGen.get() != expectedGen ||
                    openGenerationCounter.get() != expectedOpenGen ||
                    filesDirReqGen.get() != reqGen
                ) return@launch
                _filesState.update {
                    it.copy(isLoadingDir = false, errorMessage = err.message ?: "读取目录失败")
                }
            }
        }
    }

    fun loadThreadChanges() {
        val current = _threadState.value
        if (current.capabilities?.canReadDiff != true) return
        val expectedGen = filesGen.get()
        val expectedOpenGen = openGenerationCounter.get()
        val reqGen = changesReqGen.incrementAndGet()
        changesJob?.cancel()
        _filesState.update { it.copy(isLoadingChanges = true) }
        changesJob = viewModelScope.launch {
            try {
                val res = PeerClient.listChanges(
                    hostId = current.hostId,
                    threadId = current.threadId,
                    sharedWorkspaceId = current.sharedWorkspaceId,
                )
                if (filesGen.get() != expectedGen ||
                    openGenerationCounter.get() != expectedOpenGen ||
                    changesReqGen.get() != reqGen
                ) return@launch
                _filesState.update { it.copy(changes = res.changes, isLoadingChanges = false) }
            } catch (e: CancellationException) {
                throw e
            } catch (err: Throwable) {
                if (filesGen.get() != expectedGen ||
                    openGenerationCounter.get() != expectedOpenGen ||
                    changesReqGen.get() != reqGen
                ) return@launch
                _filesState.update {
                    it.copy(isLoadingChanges = false, errorMessage = err.message ?: "读取变更失败")
                }
            }
        }
    }

    private fun cancelAllFileJobsAndClearSaf() {
        fileTransferJob?.cancel()
        fileTransferJob = null
        fileSaveJob?.cancel()
        fileSaveJob = null
        fileShareJob?.cancel()
        fileShareJob = null
        pendingSafRequest = null
    }

    fun openNativeFileViewer(
        relativePath: String,
        forceRefresh: Boolean = false,
        preferFullOriginal: Boolean = false,
        siblingPaths: List<String> = emptyList(),
        displayNameOverride: String? = null,
    ) {
        val current = _threadState.value
        val wsId = current.sharedWorkspaceId ?: current.summary?.sharedWorkspaceId
        if (current.hostId.isBlank() || wsId.isNullOrBlank()) {
            showToast("当前会话缺少工作区信息，无法读取文件", P4dToastKind.Warning)
            return
        }
        val validPath = RemoteFileTransfer.validateRelativePath(relativePath)
        if (validPath == null) {
            showToast("拒绝读取非法或绝对文件路径", P4dToastKind.Warning)
            return
        }

        val previousState = _fileViewerState.value
        val resolvedSiblings = when {
            siblingPaths.isNotEmpty() -> siblingPaths.mapNotNull { RemoteFileTransfer.validateRelativePath(it) }.distinct()
            previousState.isOpen && previousState.hostId == current.hostId && previousState.sharedWorkspaceId == wsId ->
                previousState.siblingPaths
            else -> emptyList()
        }.let { list ->
            if (list.size > 1 && validPath !in list) listOf(validPath) + list else list
        }

        cancelAllFileJobsAndClearSaf()
        previousState.cachedFile?.let { RemoteFileTransfer.releasePreviewRef(app, it) }

        val gen = fileViewerGen.incrementAndGet()
        val hostId = current.hostId
        val isThreadAttachment = com.pocket4d.mobile.ui.isThreadAttachmentVirtualPath(validPath)
        val scopedCachedCaps = getCachedCapabilities(hostId, wsId)

        _fileViewerState.value = FileViewerUiState(
            isOpen = true,
            viewerGen = gen,
            hostId = hostId,
            sharedWorkspaceId = wsId,
            relativePath = validPath,
            displayNameOverride = displayNameOverride?.takeIf { it.isNotBlank() },
            siblingPaths = resolvedSiblings,
            isLoading = true,
            receivedBytes = 0L,
            totalBytes = 0L,
            textPreviewLimitBytes = RemoteFileTransfer.DEFAULT_TEXT_PREVIEW_BYTES,
        )

        fileTransferJob = viewModelScope.launch {
            // P1-R2-11 / P1-R3-02 / P1-R4-02: Strictly query and cache workspace-scoped capabilities;
            // NEVER fall back to a pre-fetch snapshot when refresh fails or epoch/authGen advanced!
            val capsAttempt = if (forceRefresh || scopedCachedCaps == null || (!isThreadAttachment && !scopedCachedCaps.supportsFileBytes)) {
                fetchAndStoreScopedCapabilities(hostId, wsId)
            } else {
                Result.success(scopedCachedCaps)
            }

            if (fileViewerGen.get() != gen) return@launch

            val effectiveCaps = capsAttempt.getOrNull()
            if (effectiveCaps == null) {
                _fileViewerState.update { st ->
                    if (st.viewerGen != gen) st
                    else st.copy(
                        isLoading = false,
                        error = RemoteFileException(
                            kind = RemoteFileErrorKind.GENERIC,
                            code = "capabilities_unavailable",
                            message = capsAttempt.exceptionOrNull()?.message ?: "无法获取当前工作区文件能力与权限配置，请点击重试。",
                            canFallbackToTextPreview = false,
                        ),
                    )
                }
                return@launch
            }

            // WO-208: Thread image attachments (.p4d-thread-attachments/<thread_id>/<rel_path>) are
            // strictly authorized by ReadThread + thread ownership on the host without requiring ReadFiles.
            if (isThreadAttachment) {
                if (!effectiveCaps.canReadThread) {
                    _fileViewerState.update { st ->
                        if (st.viewerGen != gen) st
                        else st.copy(
                            isLoading = false,
                            error = RemoteFileException(
                                kind = RemoteFileErrorKind.PERMISSION_DENIED_FILE_BYTES,
                                code = "permission_denied",
                                message = "桌面端未授予读取该会话的权限，无法查看会话图片附件。",
                                canFallbackToTextPreview = false,
                            ),
                        )
                    }
                    return@launch
                }
                fetchOriginalForCurrentGen(
                    gen = gen,
                    hostId = hostId,
                    sharedWorkspaceId = wsId,
                    validPath = validPath,
                    forceRefresh = forceRefresh,
                )
                return@launch
            }

            val isTextPath = RemoteFileTransfer.looksLikeTextPath(validPath)
            val isImagePdfHtml = RemoteFileTransfer.looksLikeImageOrPdfOrHtmlPath(validPath)
            val isHtmlOrSvg = RemoteFileTransfer.looksLikeHtmlOrSvgPath(validPath)

            // Ordinary text/code/MD/JSON defaults to fast bounded 128 KiB preview
            if (!preferFullOriginal && isTextPath && !isImagePdfHtml && effectiveCaps.canReadFiles) {
                loadBoundedTextPreviewInternal(
                    gen = gen,
                    hostId = hostId,
                    sharedWorkspaceId = wsId,
                    validPath = validPath,
                    maxBytes = RemoteFileTransfer.DEFAULT_TEXT_PREVIEW_BYTES,
                )
                return@launch
            }

            // P1-R2-11 / P1-R3-02 / WO-196: When host lacks `file_bytes_v1` (e.g. older desktop host),
            // HTML, SVG, and text/Markdown files gracefully fall back to UTF-8 `read_file` up to 512 KiB
            // so HTML/SVG/MD ALWAYS render without extra permission friction!
            if (!effectiveCaps.supportsFileBytes) {
                if (!preferFullOriginal && isTextPath && effectiveCaps.canReadFiles) {
                    loadBoundedTextPreviewInternal(
                        gen = gen,
                        hostId = hostId,
                        sharedWorkspaceId = wsId,
                        validPath = validPath,
                        maxBytes = if (isHtmlOrSvg) {
                            RemoteFileTransfer.EXPANDED_TEXT_PREVIEW_BYTES
                        } else {
                            RemoteFileTransfer.DEFAULT_TEXT_PREVIEW_BYTES
                        },
                    )
                    return@launch
                }
                _fileViewerState.update { st ->
                    if (st.viewerGen != gen) st
                    else st.copy(
                        isLoading = false,
                        error = RemoteFileException(
                            kind = RemoteFileErrorKind.UNSUPPORTED_LEGACY_HOST,
                            code = "unsupported_file_bytes",
                            message = "当前桌面端未宣告 file_bytes_v1 原件传输能力（可能为服务端尚未启用该特性，或在桌面端「设置 → 远程访问」中未开启文件原件读取权限），请确认桌面端版本与权限设置后重试。",
                            canFallbackToTextPreview = effectiveCaps.canReadFiles && isTextPath,
                        ),
                    )
                }
                return@launch
            }

            val fetched = fetchOriginalForCurrentGen(
                gen = gen,
                hostId = hostId,
                sharedWorkspaceId = wsId,
                validPath = validPath,
                forceRefresh = forceRefresh,
            )
            // WO-196: If `read_file_bytes` was denied by an older host with `allow_read_file_bytes == false`,
            // automatically fall back to `read_file` UTF-8 text for HTML / SVG so preview still renders!
            if (fetched == null && !preferFullOriginal && isHtmlOrSvg && effectiveCaps.canReadFiles && fileViewerGen.get() == gen) {
                val errKind = _fileViewerState.value.error?.kind
                if (errKind == RemoteFileErrorKind.PERMISSION_DENIED_FILE_BYTES ||
                    errKind == RemoteFileErrorKind.UNSUPPORTED_LEGACY_HOST
                ) {
                    _fileViewerState.update { st ->
                        if (st.viewerGen == gen) st.copy(isLoading = true, error = null) else st
                    }
                    loadBoundedTextPreviewInternal(
                        gen = gen,
                        hostId = hostId,
                        sharedWorkspaceId = wsId,
                        validPath = validPath,
                        maxBytes = RemoteFileTransfer.EXPANDED_TEXT_PREVIEW_BYTES,
                    )
                }
            }
        }
    }

    fun openThreadImageAttachmentViewer(
        attachment: RemoteImageAttachment,
        siblings: List<RemoteImageAttachment> = emptyList(),
    ) {
        val current = _threadState.value
        val threadId = current.threadId
        if (threadId.isBlank()) {
            showToast("当前会话上下文不可用，无法打开图片", P4dToastKind.Warning)
            return
        }
        val virtualPath = com.pocket4d.mobile.ui.buildThreadAttachmentVirtualPath(threadId, attachment.relPath)
        if (virtualPath == null) {
            showToast("图片附件路径无效", P4dToastKind.Warning)
            return
        }
        val siblingPaths = siblings.mapNotNull {
            com.pocket4d.mobile.ui.buildThreadAttachmentVirtualPath(threadId, it.relPath)
        }
        openNativeFileViewer(
            relativePath = virtualPath,
            preferFullOriginal = true,
            siblingPaths = siblingPaths,
            displayNameOverride = attachment.displayName,
        )
    }

    fun saveCurrentViewerImageToGallery() {
        val st = _fileViewerState.value
        if (!st.isOpen || st.isSavingDownload) return
        val cached = st.cachedFile
        if (cached == null || cached.format != RemoteFileFormat.IMAGE || cached.mimeType == "image/svg+xml") {
            showToast("原图尚未加载完成或格式不支持保存到相册", P4dToastKind.Warning)
            return
        }
        val gen = st.viewerGen
        val expectedIdentity = cached.identity
        val displayNameOverride = st.displayNameOverride
        fileSaveJob?.cancel()
        _fileViewerState.update {
            if (it.viewerGen == gen) it.copy(isSavingDownload = true) else it
        }
        fileSaveJob = viewModelScope.launch {
            val isStillValid = {
                fileViewerGen.get() == gen &&
                    _fileViewerState.value.isOpen &&
                    _fileViewerState.value.cachedFile?.identity == expectedIdentity
            }
            try {
                val saved = RemoteFileTransfer.saveImageToGallery(
                    context = app,
                    cached = cached,
                    displayNameOverride = displayNameOverride,
                    isStillValid = isStillValid,
                )
                if (!isStillValid()) return@launch
                _fileViewerState.update { cur ->
                    if (cur.viewerGen == gen && cur.cachedFile?.identity == expectedIdentity) {
                        cur.copy(isSavingDownload = false, savedResult = saved)
                    } else cur
                }
                showToast("已保存到相册", P4dToastKind.Success)
            } catch (e: CancellationException) {
                throw e
            } catch (e: RemoteFileException) {
                handleExportRemoteFileError(gen, cached, e, isShare = false)
            } catch (err: Throwable) {
                if (fileViewerGen.get() != gen) return@launch
                _fileViewerState.update { cur ->
                    if (cur.viewerGen == gen) cur.copy(isSavingDownload = false) else cur
                }
                showToast(err.message ?: "保存到相册失败", P4dToastKind.Error)
            }
        }
    }

    fun fetchFullOriginalForCurrentViewer(forceRefresh: Boolean = false) {
        val st = _fileViewerState.value
        if (!st.isOpen || st.hostId.isBlank() || st.sharedWorkspaceId.isBlank()) return
        openNativeFileViewer(
            relativePath = st.relativePath,
            forceRefresh = forceRefresh,
            preferFullOriginal = true,
            siblingPaths = st.siblingPaths,
        )
    }

    fun expandTextPreviewInViewer() {
        val st = _fileViewerState.value
        if (!st.isOpen || st.hostId.isBlank() || st.sharedWorkspaceId.isBlank()) return
        val nextLimit = RemoteFileTransfer.EXPANDED_TEXT_PREVIEW_BYTES
        if (st.cachedFile != null) {
            _fileViewerState.update {
                if (it.viewerGen == st.viewerGen) it.copy(textPreviewLimitBytes = nextLimit) else it
            }
            return
        }
        val gen = st.viewerGen
        fileTransferJob?.cancel()
        _fileViewerState.update {
            if (it.viewerGen == gen) it.copy(isLoading = true, error = null, textPreviewLimitBytes = nextLimit) else it
        }
        fileTransferJob = viewModelScope.launch {
            loadBoundedTextPreviewInternal(
                gen = gen,
                hostId = st.hostId,
                sharedWorkspaceId = st.sharedWorkspaceId,
                validPath = st.relativePath,
                maxBytes = nextLimit,
            )
        }
    }

    fun loadLegacyTextPreviewInViewer(maxBytes: Int = RemoteFileTransfer.DEFAULT_TEXT_PREVIEW_BYTES) {
        val st = _fileViewerState.value
        if (!st.isOpen || st.hostId.isBlank() || st.sharedWorkspaceId.isBlank()) return
        val gen = st.viewerGen
        fileTransferJob?.cancel()
        _fileViewerState.update {
            if (it.viewerGen == gen) it.copy(isLoading = true, error = null, textPreviewLimitBytes = maxBytes) else it
        }
        fileTransferJob = viewModelScope.launch {
            loadBoundedTextPreviewInternal(
                gen = gen,
                hostId = st.hostId,
                sharedWorkspaceId = st.sharedWorkspaceId,
                validPath = st.relativePath,
                maxBytes = maxBytes,
            )
        }
    }

    private suspend fun loadBoundedTextPreviewInternal(
        gen: Long,
        hostId: String,
        sharedWorkspaceId: String,
        validPath: String,
        maxBytes: Int,
    ) {
        try {
            val (preview, format) = RemoteFileTransfer.fetchLegacyTextPreview(
                hostId = hostId,
                sharedWorkspaceId = sharedWorkspaceId,
                relativePath = validPath,
                maxBytes = maxBytes,
            )
            if (fileViewerGen.get() != gen) return
            _fileViewerState.update { cur ->
                if (cur.viewerGen != gen) cur
                else cur.copy(
                    isLoading = false,
                    legacyPreview = preview,
                    legacyFormat = format,
                    textPreviewLimitBytes = maxBytes,
                    error = null,
                )
            }
        } catch (e: CancellationException) {
            throw e
        } catch (e: RemoteFileException) {
            if (fileViewerGen.get() != gen) return
            _fileViewerState.update { cur ->
                if (cur.viewerGen != gen) cur else cur.copy(isLoading = false, error = e)
            }
        } catch (e: Exception) {
            if (fileViewerGen.get() != gen) return
            _fileViewerState.update { cur ->
                if (cur.viewerGen != gen) cur
                else cur.copy(
                    isLoading = false,
                    error = RemoteFileException(
                        kind = RemoteFileErrorKind.GENERIC,
                        code = "read_file_failed",
                        message = e.message ?: "读取文本预览失败",
                    ),
                )
            }
        }
    }

    private suspend fun fetchOriginalForCurrentGen(
        gen: Long,
        hostId: String,
        sharedWorkspaceId: String,
        validPath: String,
        forceRefresh: Boolean,
    ): CachedRemoteFile? {
        try {
            val cached = RemoteFileTransfer.fetchOriginalToCache(
                context = app,
                hostId = hostId,
                sharedWorkspaceId = sharedWorkspaceId,
                relativePath = validPath,
                forceRefresh = forceRefresh,
                onProgress = { received, total ->
                    _fileViewerState.update { st ->
                        if (st.viewerGen == gen && st.isOpen) {
                            st.copy(receivedBytes = received, totalBytes = total)
                        } else st
                    }
                },
            )
            if (fileViewerGen.get() != gen) return null
            RemoteFileTransfer.acquirePreviewRef(cached)
            _fileViewerState.update { st ->
                if (st.viewerGen != gen) {
                    RemoteFileTransfer.releasePreviewRef(app, cached)
                    st
                } else {
                    st.cachedFile?.let { old ->
                        if (old.identity != cached.identity) {
                            RemoteFileTransfer.releasePreviewRef(app, old)
                        }
                    }
                    st.copy(
                        isLoading = false,
                        receivedBytes = cached.totalBytes,
                        totalBytes = cached.totalBytes,
                        cachedFile = cached,
                        error = null,
                    )
                }
            }
            return cached
        } catch (e: CancellationException) {
            throw e
        } catch (e: RemoteFileException) {
            if (fileViewerGen.get() != gen) return null
            if (e.kind == RemoteFileErrorKind.PERMISSION_DENIED_FILE_BYTES) {
                refreshHostCapabilitiesSilently(hostId, sharedWorkspaceId)
            }
            _fileViewerState.update { st ->
                if (st.viewerGen != gen) st else st.copy(isLoading = false, error = e)
            }
            return null
        } catch (e: Exception) {
            if (fileViewerGen.get() != gen) return null
            _fileViewerState.update { st ->
                if (st.viewerGen != gen) st
                else st.copy(
                    isLoading = false,
                    error = RemoteFileException(
                        kind = RemoteFileErrorKind.GENERIC,
                        code = "transfer_error",
                        message = e.message ?: "读取文件失败",
                        canFallbackToTextPreview = RemoteFileTransfer.looksLikeTextPath(validPath),
                    ),
                )
            }
            return null
        }
    }

    private fun refreshHostCapabilitiesSilently(hostId: String, sharedWorkspaceId: String?) {
        viewModelScope.launch {
            fetchAndStoreScopedCapabilities(hostId, sharedWorkspaceId)
        }
    }

    fun cancelFileViewerLoad() {
        closeFileViewer()
    }

    fun closeFileViewer() {
        val prev = _fileViewerState.value
        fileViewerGen.incrementAndGet()
        cancelAllFileJobsAndClearSaf()
        prev.cachedFile?.let { RemoteFileTransfer.releasePreviewRef(app, it) }
        _fileViewerState.value = FileViewerUiState()
    }

    fun saveCurrentViewerFileToDownloadsApi29Plus() {
        val st = _fileViewerState.value
        if (!st.isOpen || st.isSavingDownload) return
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.Q) return

        val gen = st.viewerGen
        fileSaveJob?.cancel()
        _fileViewerState.update {
            if (it.viewerGen == gen) {
                it.copy(isSavingDownload = true, saveWrittenBytes = 0L, saveTotalBytes = it.cachedFile?.totalBytes ?: 0L)
            } else it
        }

        fileSaveJob = viewModelScope.launch {
            if (Build.VERSION.SDK_INT < Build.VERSION_CODES.Q) {
                _fileViewerState.update { if (it.viewerGen == gen) it.copy(isSavingDownload = false) else it }
                return@launch
            }
            val cached = st.cachedFile ?: run {
                val fetched = fetchOriginalForCurrentGen(
                    gen = gen,
                    hostId = st.hostId,
                    sharedWorkspaceId = st.sharedWorkspaceId,
                    validPath = st.relativePath,
                    forceRefresh = false,
                )
                if (fetched == null) {
                    _fileViewerState.update { if (it.viewerGen == gen) it.copy(isSavingDownload = false) else it }
                    return@launch
                }
                fetched
            }

            val expectedIdentity = cached.identity
            val isStillValid = {
                fileViewerGen.get() == gen &&
                    _fileViewerState.value.isOpen &&
                    _fileViewerState.value.cachedFile?.identity == expectedIdentity
            }

            try {
                val saved = RemoteFileTransfer.saveToPublicDownloadsApi29Plus(
                    context = app,
                    cached = cached,
                    isStillValid = isStillValid,
                    onProgress = { written, total ->
                        _fileViewerState.update { cur ->
                            if (cur.viewerGen == gen && cur.cachedFile?.identity == expectedIdentity) {
                                cur.copy(saveWrittenBytes = written, saveTotalBytes = total)
                            } else cur
                        }
                    },
                )
                if (!isStillValid()) return@launch
                val nextCount = _savedDownloadsCount.value + 1
                _savedDownloadsCount.value = nextCount
                uiPrefs.edit().putInt(KEY_SAVED_DOWNLOADS_COUNT, nextCount).apply()
                _fileViewerState.update { cur ->
                    if (cur.viewerGen == gen && cur.cachedFile?.identity == expectedIdentity) {
                        cur.copy(
                            isSavingDownload = false,
                            saveWrittenBytes = cached.totalBytes,
                            saveTotalBytes = cached.totalBytes,
                            savedResult = saved,
                        )
                    } else cur
                }
                showToast("已保存至 ${saved.locationLabel}", P4dToastKind.Success)
            } catch (e: CancellationException) {
                throw e
            } catch (e: RemoteFileException) {
                handleExportRemoteFileError(gen, cached, e, isShare = false)
            } catch (err: Throwable) {
                if (fileViewerGen.get() != gen) return@launch
                _fileViewerState.update { cur ->
                    if (cur.viewerGen == gen) cur.copy(isSavingDownload = false) else cur
                }
                showToast(err.message ?: "保存到下载目录失败", P4dToastKind.Error)
            }
        }
    }

    fun prepareSafExport(): CachedRemoteFile? {
        val st = _fileViewerState.value
        val cached = st.cachedFile ?: return null
        pendingSafRequest = st.viewerGen to cached
        return cached
    }

    fun clearPendingSafExport() {
        pendingSafRequest = null
    }

    fun saveCurrentViewerFileToSafUri(destUri: Uri) {
        val bound = pendingSafRequest
        pendingSafRequest = null
        if (bound == null) {
            // P1-R2-09: Always delete newly created orphan SAF document when context already changed!
            cleanupScope.launch { RemoteFileTransfer.deleteSafDocumentBestEffort(app, destUri) }
            showToast("文件上下文已变更，已取消旧的保存操作", P4dToastKind.Warning)
            return
        }
        val (gen, cached) = bound
        val expectedIdentity = cached.identity
        val isStillValid = {
            fileViewerGen.get() == gen &&
                _fileViewerState.value.isOpen &&
                _fileViewerState.value.cachedFile?.identity == expectedIdentity
        }
        if (!isStillValid()) {
            cleanupScope.launch { RemoteFileTransfer.deleteSafDocumentBestEffort(app, destUri) }
            showToast("当前已切换到其他文件，已取消旧的保存操作", P4dToastKind.Warning)
            return
        }

        fileSaveJob?.cancel()
        _fileViewerState.update { cur ->
            if (cur.viewerGen == gen && cur.cachedFile?.identity == expectedIdentity) {
                cur.copy(isSavingDownload = true, saveWrittenBytes = 0L, saveTotalBytes = cached.totalBytes)
            } else cur
        }

        fileSaveJob = viewModelScope.launch {
            try {
                val saved = RemoteFileTransfer.copyCachedFileToUri(
                    context = app,
                    cached = cached,
                    destUri = destUri,
                    isStillValid = isStillValid,
                    onProgress = { written, total ->
                        _fileViewerState.update { cur ->
                            if (cur.viewerGen == gen && cur.cachedFile?.identity == expectedIdentity) {
                                cur.copy(saveWrittenBytes = written, saveTotalBytes = total)
                            } else cur
                        }
                    },
                )
                if (!isStillValid()) return@launch
                val nextCount = _savedDownloadsCount.value + 1
                _savedDownloadsCount.value = nextCount
                uiPrefs.edit().putInt(KEY_SAVED_DOWNLOADS_COUNT, nextCount).apply()
                _fileViewerState.update { cur ->
                    if (cur.viewerGen == gen && cur.cachedFile?.identity == expectedIdentity) {
                        cur.copy(
                            isSavingDownload = false,
                            saveWrittenBytes = cached.totalBytes,
                            saveTotalBytes = cached.totalBytes,
                            savedResult = saved,
                        )
                    } else cur
                }
                showToast("已保存文件：${saved.displayName}", P4dToastKind.Success)
            } catch (e: CancellationException) {
                throw e
            } catch (e: RemoteFileException) {
                handleExportRemoteFileError(gen, cached, e, isShare = false)
            } catch (err: Throwable) {
                if (fileViewerGen.get() != gen) return@launch
                _fileViewerState.update { cur ->
                    if (cur.viewerGen == gen) cur.copy(isSavingDownload = false) else cur
                }
                showToast(err.message ?: "保存文件失败", P4dToastKind.Error)
            }
        }
    }

    fun openCurrentViewerFileExternally(shareMode: Boolean) {
        val st = _fileViewerState.value
        if (!st.isOpen || st.isSharing) return
        val gen = st.viewerGen

        fileShareJob?.cancel()
        _fileViewerState.update { if (it.viewerGen == gen) it.copy(isSharing = true) else it }

        fileShareJob = viewModelScope.launch {
            val cached = st.cachedFile ?: run {
                val fetched = fetchOriginalForCurrentGen(
                    gen = gen,
                    hostId = st.hostId,
                    sharedWorkspaceId = st.sharedWorkspaceId,
                    validPath = st.relativePath,
                    forceRefresh = false,
                )
                if (fetched == null) {
                    _fileViewerState.update { if (it.viewerGen == gen) it.copy(isSharing = false) else it }
                    return@launch
                }
                fetched
            }

            val expectedIdentity = cached.identity
            val isStillValid = {
                fileViewerGen.get() == gen &&
                    _fileViewerState.value.isOpen &&
                    _fileViewerState.value.cachedFile?.identity == expectedIdentity
            }

            // P2-R2-02: Unknown/conflict binaries are save-only (block BOTH ACTION_VIEW and ACTION_SEND!)
            if (cached.format == RemoteFileFormat.BINARY) {
                _fileViewerState.update { if (it.viewerGen == gen) it.copy(isSharing = false) else it }
                showToast("未知或格式冲突文件仅支持保存到本地", P4dToastKind.Warning)
                return@launch
            }

            try {
                val matchingSaved = _fileViewerState.value.savedResult
                    ?.takeIf { it.fileIdentity == expectedIdentity }
                val uri = RemoteFileTransfer.resolveShareUri(
                    context = app,
                    cached = cached,
                    existingPublicResult = matchingSaved,
                )
                if (!isStillValid()) return@launch
                _fileViewerState.update { cur ->
                    if (cur.viewerGen == gen) cur.copy(isSharing = false) else cur
                }
                val launched = if (shareMode) {
                    RemoteFileTransfer.shareWithOtherApp(app, uri, cached.mimeType, cached.displayName)
                } else {
                    RemoteFileTransfer.openWithSystemApp(app, uri, cached.mimeType, cached.displayName)
                }
                if (!launched) {
                    showToast("未找到可处理该文件类型的系统应用", P4dToastKind.Warning)
                }
            } catch (e: CancellationException) {
                throw e
            } catch (e: RemoteFileException) {
                handleExportRemoteFileError(gen, cached, e, isShare = true)
            } catch (err: Throwable) {
                if (fileViewerGen.get() != gen) return@launch
                _fileViewerState.update { cur ->
                    if (cur.viewerGen == gen) cur.copy(isSharing = false) else cur
                }
                showToast(err.message ?: "调起系统应用失败", P4dToastKind.Error)
            }
        }
    }

    private fun handleExportRemoteFileError(
        gen: Long,
        cached: CachedRemoteFile,
        e: RemoteFileException,
        isShare: Boolean,
    ) {
        if (fileViewerGen.get() != gen) return
        val shouldEvict = e.kind in setOf(
            RemoteFileErrorKind.PERMISSION_DENIED_FILE_BYTES,
            RemoteFileErrorKind.SECURITY_PATH_REJECTED,
            RemoteFileErrorKind.FILE_CHANGED_OR_CORRUPT,
            RemoteFileErrorKind.NOT_FOUND,
        )
        if (shouldEvict) {
            RemoteFileTransfer.releasePreviewRef(app, cached)
            refreshHostCapabilitiesSilently(cached.hostId, cached.sharedWorkspaceId)
        }
        _fileViewerState.update { cur ->
            if (cur.viewerGen != gen) cur
            else cur.copy(
                isSavingDownload = false,
                isSharing = false,
                cachedFile = if (shouldEvict) null else cur.cachedFile,
                savedResult = if (shouldEvict) null else cur.savedResult,
                error = if (shouldEvict) e else cur.error,
            )
        }
        showToast(
            e.message.ifBlank { if (isShare) "分享前校验失败" else "保存前校验失败" },
            P4dToastKind.Warning,
        )
    }

    // -----------------------------------------------------------------------
    // Android In-App Self-Update (`WO-199` / `WO-203`)
    // -----------------------------------------------------------------------

    fun setUpdateSource(source: UpdateSource) {
        if (_updateSource.value == source) return
        _updateSource.value = source
        uiPrefs.edit().putString(KEY_UPDATE_SOURCE, source.wire).apply()
    }

    fun checkForAppUpdate(manual: Boolean = true) {
        val current = _appUpdateState.value
        if (current is AppUpdateUiState.Downloading || current is AppUpdateUiState.Verifying) {
            return
        }
        if (manual && current is AppUpdateUiState.Checking) {
            return
        }

        val previousReady = current as? AppUpdateUiState.ReadyToInstall
        val source = _updateSource.value
        val gen = appUpdateOpGen.incrementAndGet()
        appUpdateJob?.cancel()
        if (manual) {
            _appUpdateState.value = AppUpdateUiState.Checking
        }

        appUpdateJob = viewModelScope.launch {
            try {
                when (val result = AppUpdater.checkLatestRelease(currentAppVersion, source = source)) {
                    is UpdateCheckResult.UpdateAvailable -> {
                        if (appUpdateOpGen.get() != gen) return@launch
                        val release = result.release
                        if (previousReady != null &&
                            previousReady.release.tagName == release.tagName &&
                            previousReady.apkFile.isFile
                        ) {
                            _appUpdateState.value = previousReady.copy(
                                release = release,
                                needsUnknownSourcesPermission = !AppUpdater.canInstallPackages(app),
                            )
                        } else {
                            _appUpdateState.value = AppUpdateUiState.Available(release)
                        }
                    }
                    is UpdateCheckResult.UpToDate -> {
                        if (appUpdateOpGen.get() != gen) return@launch
                        if (manual) {
                            _appUpdateState.value = AppUpdateUiState.UpToDate
                        }
                    }
                }
            } catch (e: CancellationException) {
                throw e
            } catch (t: Throwable) {
                if (appUpdateOpGen.get() != gen) return@launch
                if (manual) {
                    _appUpdateState.value = AppUpdateUiState.Error(
                        message = formatAppUpdateError(t),
                        failedRelease = null,
                    )
                }
            }
        }
    }

    fun startAppUpdateDownload(release: AndroidReleaseInfo) {
        val gen = appUpdateOpGen.incrementAndGet()
        val source = _updateSource.value
        val initialTotal = if (release.apkSize > 0L) release.apkSize else -1L
        appUpdateJob?.cancel()
        _appUpdateState.value = AppUpdateUiState.Downloading(
            release = release,
            progress = if (initialTotal > 0L) 0f else -1f,
            downloadedBytes = 0L,
            totalBytes = initialTotal,
        )

        appUpdateJob = viewModelScope.launch {
            try {
                val apkFile = AppUpdater.downloadAndVerifyApk(
                    context = app,
                    release = release,
                    onProgress = { downloaded, total ->
                        if (appUpdateOpGen.get() != gen) return@downloadAndVerifyApk
                        val resolvedTotal = when {
                            total > 0L -> total
                            release.apkSize > 0L -> release.apkSize
                            else -> -1L
                        }
                        val progress = if (resolvedTotal > 0L) {
                            (downloaded.toFloat() / resolvedTotal.toFloat()).coerceIn(0f, 1f)
                        } else {
                            -1f
                        }
                        _appUpdateState.value = AppUpdateUiState.Downloading(
                            release = release,
                            progress = progress,
                            downloadedBytes = downloaded,
                            totalBytes = resolvedTotal,
                        )
                    },
                    onVerifying = {
                        if (appUpdateOpGen.get() != gen) return@downloadAndVerifyApk
                        _appUpdateState.value = AppUpdateUiState.Verifying(release)
                    },
                    source = source,
                )
                if (appUpdateOpGen.get() != gen) return@launch
                _appUpdateState.value = AppUpdateUiState.ReadyToInstall(
                    release = release,
                    apkFile = apkFile,
                    needsUnknownSourcesPermission = !AppUpdater.canInstallPackages(app),
                )
            } catch (e: CancellationException) {
                throw e
            } catch (t: Throwable) {
                if (appUpdateOpGen.get() != gen) return@launch
                _appUpdateState.value = AppUpdateUiState.Error(
                    message = formatAppUpdateError(t),
                    failedRelease = release,
                )
            }
        }
    }

    fun cancelAppUpdateDownload() {
        val current = _appUpdateState.value
        appUpdateOpGen.incrementAndGet()
        appUpdateJob?.cancel()
        appUpdateJob = null
        when (current) {
            is AppUpdateUiState.Downloading -> {
                _appUpdateState.value = AppUpdateUiState.Available(current.release)
            }
            is AppUpdateUiState.Verifying -> {
                _appUpdateState.value = AppUpdateUiState.Available(current.release)
            }
            else -> Unit
        }
    }

    fun retryAppUpdate() {
        val current = _appUpdateState.value
        if (current is AppUpdateUiState.Error && current.failedRelease != null) {
            startAppUpdateDownload(current.failedRelease)
        } else {
            checkForAppUpdate(manual = true)
        }
    }

    fun installReadyApk(context: Context) {
        val ready = _appUpdateState.value as? AppUpdateUiState.ReadyToInstall ?: return
        if (!ready.apkFile.isFile) {
            _appUpdateState.value = AppUpdateUiState.Available(ready.release)
            showToast("安装包缓存已被清理，请重新下载", P4dToastKind.Warning)
            return
        }

        if (!AppUpdater.canInstallPackages(context)) {
            _appUpdateState.value = ready.copy(needsUnknownSourcesPermission = true)
            val opened = runCatching {
                context.startActivity(AppUpdater.createUnknownSourcesSettingsIntent(context))
            }.isSuccess
            if (!opened) {
                showToast("无法打开安装未知应用设置，请在系统设置中手动开启", P4dToastKind.Warning)
            }
            return
        }

        if (ready.needsUnknownSourcesPermission) {
            _appUpdateState.value = ready.copy(needsUnknownSourcesPermission = false)
        }
        val launched = runCatching {
            context.startActivity(AppUpdater.createInstallIntent(context, ready.apkFile))
        }.isSuccess
        if (!launched) {
            showToast("无法调起系统安装器，请稍后重试", P4dToastKind.Error)
        }
    }

    fun refreshAppUpdateInstallPermission() {
        val ready = _appUpdateState.value as? AppUpdateUiState.ReadyToInstall ?: return
        if (!ready.apkFile.isFile) {
            _appUpdateState.value = AppUpdateUiState.Available(ready.release)
            return
        }
        val needsPerm = !AppUpdater.canInstallPackages(app)
        if (ready.needsUnknownSourcesPermission != needsPerm) {
            _appUpdateState.value = ready.copy(needsUnknownSourcesPermission = needsPerm)
        }
    }

    private fun formatAppUpdateError(t: Throwable): String = when (t) {
        is UnknownHostException, is ConnectException -> "网络连接失败，请检查网络后重试"
        is SocketTimeoutException -> "连接超时，请检查网络后重试"
        is SSLException -> "安全连接失败，请检查网络或系统时间"
        else -> t.message?.trim()?.takeIf { it.isNotEmpty() } ?: "检查或下载更新失败，请重试"
    }

    override fun onCleared() {
        appUpdateJob?.cancel()
        appUpdateJob = null
        flushPersistedScrollAnchors()
        cancelAllFileJobsAndClearSaf()
        _fileViewerState.value.cachedFile?.let { RemoteFileTransfer.releasePreviewRef(app, it) }
        cancelAllDetailBackgroundJobs()
        deepLinkJob?.cancel()
        deepLinkPreBuffer = null
        coldAnchorContinuationJob?.cancel()
        coldAnchorContinuationJob = null
        homeRefreshJob?.cancel()
        homeLoadMoreJob?.cancel()
        attentionRefreshJob?.cancel()
        attentionLoadMoreJob?.cancel()
        searchDebounceJob?.cancel()
        searchLoadMoreJob?.cancel()
        createThreadJob?.cancel()
        cancelSubSessionsJobs()
        indexInvalidationJobs.values.forEach { it.cancel() }
        indexInvalidationJobs.clear()
        attachmentUploadJobs.values.forEach { it.second.cancel() }
        attachmentUploadJobs.clear()
        unsubscribeActiveIfAny()
        unsubscribeIndexIfAny()
        super.onCleared()
    }

    companion object {
        private const val KEY_THEME_PREF = "p4d_theme_preference"
        private const val KEY_UPDATE_SOURCE = "p4d_update_source"
        private const val KEY_ARCHIVED_THREADS = "p4d_archived_threads"
        private const val KEY_MANUAL_UNREAD_THREADS = "p4d_manual_unread_threads"
        private const val KEY_MANUAL_READ_THREADS = "p4d_manual_read_threads"
        private const val KEY_SAVED_DOWNLOADS_COUNT = "p4d_saved_downloads_count"
        private const val KEY_ACTIVE_HOME_TAB = "p4d_active_home_tab"
        private const val KEY_LAST_DETAIL_HOST = "p4d_last_detail_host"
        private const val KEY_LAST_DETAIL_THREAD = "p4d_last_detail_thread"
        private const val KEY_LAST_DETAIL_WS = "p4d_last_detail_ws"
        private const val KEY_LAST_WORKSPACE_ID = "p4d_last_workspace_id"
        private const val KEY_LAST_HARNESS = "p4d_last_harness"
        private const val KEY_LAST_BOARD_MODE = "p4d_last_board_mode"
        private const val KEY_LAST_BOARD_SCOPE = "p4d_last_board_scope"
        private const val KEY_LAST_ATTN_ALL_WS = "p4d_last_attn_all_ws"
        private const val KEY_HOME_SCROLL_INDEX = "p4d_home_scroll_index"
        private const val KEY_HOME_SCROLL_OFFSET = "p4d_home_scroll_offset"
        private const val KEY_HOME_SCROLL_ANCHOR_JSON = "p4d_home_scroll_anchor_v2"
        private const val KEY_SCROLL_ANCHORS_JSON = "p4d_scroll_anchors_v1"
        private const val MAX_PERSISTED_SCROLL_ANCHORS = 48
        private const val MAX_PRE_SNAPSHOT_BUFFER = 256
        private const val MAX_CATCHUP_PAGES = 20
        private const val MAX_LOCATE_PENDING_PAGES = 10
        private const val MAX_ANCHOR_RESTORE_PAGES = 15
        private const val MAX_LEGACY_FILL_PAGES = 6
        private const val MAX_ANCHOR_SHIFT_EXTRA_PAGES = 8
        private const val MAX_PRESERVE_REFRESH_PAGES = 25
        private const val MAX_DEEP_REFRESH_PAGES = 100
        private const val LEGACY_TARGET_PAGE_FILL = 20
        private const val MAX_PENDING_IMAGES_PER_MESSAGE = 4
        private const val MAX_PENDING_FILES_PER_MESSAGE = 8
    }
}

internal const val PROVISIONAL_REMOTE_ITEM_SEQ_BASE: Long = 1L shl 60

internal fun TreeMap<Long, SequencedTranscriptItem>.firstRealSeqOrNull(): Long? {
    val realHead = headMap(PROVISIONAL_REMOTE_ITEM_SEQ_BASE, false)
    return if (realHead.isEmpty()) null else realHead.firstKey()
}

internal fun TreeMap<Long, SequencedTranscriptItem>.lastRealSeqOrNull(): Long? {
    val realHead = headMap(PROVISIONAL_REMOTE_ITEM_SEQ_BASE, false)
    return if (realHead.isEmpty()) null else realHead.lastKey()
}

internal fun TreeMap<Long, SequencedTranscriptItem>.nextProvisionalTranscriptSeq(): Long {
    val lastKey = if (isEmpty()) null else lastKey()
    return if (lastKey != null && lastKey >= PROVISIONAL_REMOTE_ITEM_SEQ_BASE) {
        lastKey + 1L
    } else {
        PROVISIONAL_REMOTE_ITEM_SEQ_BASE
    }
}

internal fun TreeMap<Long, SequencedTranscriptItem>.putRealTranscriptItem(
    item: SequencedTranscriptItem,
) {
    val provisionalTail = tailMap(PROVISIONAL_REMOTE_ITEM_SEQ_BASE, true)
    if (provisionalTail.isNotEmpty()) {
        val staleKeys = provisionalTail.entries
            .filter { it.value.item.id == item.item.id }
            .map { it.key }
        staleKeys.forEach { remove(it) }
    }
    this[item.itemSeq] = item
}

internal fun TreeMap<Long, SequencedTranscriptItem>.applyStreamTextDelta(
    itemId: String,
    delta: String,
): Boolean {
    if (itemId.isEmpty() || delta.isEmpty()) return false
    val key = entries.lastOrNull {
        val itItem = it.value.item
        itItem is TranscriptItem.AssistantMessage && itItem.id == itemId
    }?.key
    if (key != null) {
        val existing = this[key] ?: return false
        val msg = existing.item as TranscriptItem.AssistantMessage
        this[key] = existing.copy(
            item = msg.copy(content = msg.content + delta, isStreaming = true),
        )
        return true
    }
    val seq = nextProvisionalTranscriptSeq()
    this[seq] = SequencedTranscriptItem(
        itemSeq = seq,
        item = TranscriptItem.AssistantMessage(
            id = itemId,
            content = delta,
            timestamp = "刚刚",
            isStreaming = true,
        ),
    )
    return true
}

internal fun TreeMap<Long, SequencedTranscriptItem>.applyReasoningDelta(
    itemId: String,
    delta: String,
    isSummary: Boolean,
): Boolean {
    if (itemId.isEmpty() || delta.isEmpty()) return false
    val key = entries.lastOrNull {
        val itItem = it.value.item
        itItem is TranscriptItem.ToolCall && itItem.record.id == itemId
    }?.key
    if (key != null) {
        val existing = this[key] ?: return false
        val tool = existing.item as TranscriptItem.ToolCall
        val record = tool.record
        val updated = if (isSummary) {
            record.copy(summary = record.summary + delta)
        } else if (record.payload is ToolPayload.Text) {
            record.copy(payload = ToolPayload.Text(record.payload.detail + delta))
        } else {
            record
        }
        this[key] = existing.copy(item = TranscriptItem.ToolCall(updated))
        return true
    }
    val seq = nextProvisionalTranscriptSeq()
    val summary = if (isSummary && delta.isNotBlank()) {
        "思考：${delta.trim()}"
    } else {
        "正在思考…"
    }
    this[seq] = SequencedTranscriptItem(
        itemSeq = seq,
        item = TranscriptItem.ToolCall(
            ToolCallRecord(
                id = itemId,
                category = "Agent",
                toolName = "reasoning",
                summary = summary,
                status = "Running",
                lineCount = null,
                durationMs = null,
                payload = ToolPayload.Text(delta),
                expanded = false,
            ),
        ),
    )
    return true
}

internal fun TreeMap<Long, SequencedTranscriptItem>.applyToolOutputDelta(
    itemId: String,
    delta: String,
): Boolean {
    if (itemId.isEmpty() || delta.isEmpty()) return false
    val key = entries.lastOrNull {
        val itItem = it.value.item
        itItem is TranscriptItem.ToolCall && itItem.record.id == itemId
    }?.key
    if (key != null) {
        val existing = this[key] ?: return false
        val tool = existing.item as TranscriptItem.ToolCall
        val record = tool.record
        val updated = when (val p = record.payload) {
            is ToolPayload.Command -> record.copy(payload = p.copy(output = p.output + delta))
            is ToolPayload.Text -> record.copy(payload = p.copy(detail = p.detail + delta))
            is ToolPayload.ReadResult -> record.copy(payload = p.copy(preview = p.preview + delta))
            is ToolPayload.Diff -> record
        }
        this[key] = existing.copy(item = TranscriptItem.ToolCall(updated))
        return true
    }
    val seq = nextProvisionalTranscriptSeq()
    this[seq] = SequencedTranscriptItem(
        itemSeq = seq,
        item = TranscriptItem.ToolCall(
            ToolCallRecord(
                id = itemId,
                category = "Exec",
                toolName = "tool",
                summary = "工具输出…",
                status = "Running",
                lineCount = null,
                durationMs = null,
                payload = ToolPayload.Text(delta),
                expanded = false,
            ),
        ),
    )
    return true
}
