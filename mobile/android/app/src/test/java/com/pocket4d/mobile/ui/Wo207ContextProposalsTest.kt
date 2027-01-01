package com.pocket4d.mobile.ui

import com.pocket4d.mobile.data.ContextFactKind
import com.pocket4d.mobile.data.ContextFactScope
import com.pocket4d.mobile.data.ModelParsers
import com.pocket4d.mobile.data.RemoteCapabilities
import com.pocket4d.mobile.data.RemoteContextProposalPayload
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class Wo207ContextProposalsTest {

    @Test
    fun `computePendingStripState combines approvals, questions, and context proposals accurately`() {
        val none = computePendingStripState(
            pendingApprovalsCount = 0,
            pendingQuestionsCount = 0,
            questionPromptCount = 0,
            pendingProposalsCount = 0,
        )
        assertFalse(none.visible)
        assertEquals(0, none.totalPendingCount)
        assertEquals(0, none.pendingProposalsCount)
        assertEquals("", none.summaryText)

        val proposalsOnly = computePendingStripState(
            pendingApprovalsCount = 0,
            pendingQuestionsCount = 0,
            pendingProposalsCount = 2,
        )
        assertTrue(proposalsOnly.visible)
        assertEquals(2, proposalsOnly.totalPendingCount)
        assertEquals(2, proposalsOnly.pendingProposalsCount)
        assertEquals("2 条事实待审批", proposalsOnly.summaryText)

        val approvalAndProposals = computePendingStripState(
            pendingApprovalsCount = 1,
            pendingQuestionsCount = 0,
            pendingProposalsCount = 2,
        )
        assertTrue(approvalAndProposals.visible)
        assertEquals(3, approvalAndProposals.totalPendingCount)
        assertEquals("1 条命令待批准 · 2 条事实待审批", approvalAndProposals.summaryText)

        val questionAndProposals = computePendingStripState(
            pendingApprovalsCount = 0,
            pendingQuestionsCount = 1,
            questionPromptCount = 3,
            pendingProposalsCount = 1,
        )
        assertTrue(questionAndProposals.visible)
        assertEquals(2, questionAndProposals.totalPendingCount)
        assertEquals("3 个问题待回答 · 1 条事实待审批", questionAndProposals.summaryText)

        val allThree = computePendingStripState(
            pendingApprovalsCount = 1,
            pendingQuestionsCount = 1,
            questionPromptCount = 2,
            pendingProposalsCount = 3,
        )
        assertTrue(allThree.visible)
        assertEquals(5, allThree.totalPendingCount)
        assertEquals("命令待批准 · 2 个问题待回答 · 3 条事实待审批", allThree.summaryText)

        val multiApprovalsAllThree = computePendingStripState(
            pendingApprovalsCount = 2,
            pendingQuestionsCount = 1,
            questionPromptCount = 2,
            pendingProposalsCount = 1,
        )
        assertTrue(multiApprovalsAllThree.visible)
        assertEquals(4, multiApprovalsAllThree.totalPendingCount)
        assertEquals("2 条命令待批准 · 2 个问题待回答 · 1 条事实待审批", multiApprovalsAllThree.summaryText)
    }

    @Test
    fun `RemoteContextProposal parses Fact and CredentialGuide payloads from JSON`() {
        val factJson = """
            {
              "proposal_id": "cp-fact-1",
              "thread_id": "thr-100",
              "project_id": "proj-1",
              "proposal_seq": 42,
              "source_item_id": "msg-7",
              "source_item_seq": 12,
              "payload": {
                "kind": "fact",
                "topic_key": "release.versioning.semver",
                "fact_kind": "task_constraint",
                "content": "新功能递增 minor，仅修 bug 递增 patch",
                "suggested_scope": "project"
              },
              "status": "pending",
              "created_at_ms": 1750000000123
            }
        """.trimIndent()

        val factProposal = ModelParsers.parseContextProposalJson(factJson)
        assertEquals("cp-fact-1", factProposal.proposalId)
        assertEquals("thr-100", factProposal.threadId)
        assertEquals("proj-1", factProposal.projectId)
        assertEquals(42L, factProposal.proposalSeq)
        assertEquals("msg-7", factProposal.sourceItemId)
        assertEquals(12L, factProposal.sourceItemSeq)
        assertTrue(factProposal.isFact)
        assertFalse(factProposal.isCredentialGuide)
        assertTrue(factProposal.isPending)

        val factPayload = factProposal.payload as RemoteContextProposalPayload.Fact
        assertEquals("release.versioning.semver", factPayload.topicKey)
        assertEquals(ContextFactKind.TASK_CONSTRAINT, factPayload.factKind)
        assertEquals("约束", factPayload.factKind.label)
        assertEquals("新功能递增 minor，仅修 bug 递增 patch", factPayload.content)
        assertEquals(ContextFactScope.PROJECT, factPayload.suggestedScope)
        assertEquals("项目", factPayload.suggestedScope.label)

        val credJson = """
            {
              "proposal_id": "cp-cred-2",
              "thread_id": "thr-100",
              "project_id": "proj-1",
              "proposal_seq": 43,
              "payload": {
                "kind": "credential_guide",
                "alias": "gitcode_release_token",
                "purpose": "GitCode 双发代码与 Release 附件直传",
                "allowed_actions": ["git push gitcode", "POST /api/v5/repos/releases"],
                "usage_hint": "从用户环境变量 GITCODE_TOKEN 读取，严禁回显明文",
                "require_approval": true
              },
              "status": "pending",
              "created_at_ms": 1750000000456
            }
        """.trimIndent()

        val credProposal = ModelParsers.parseContextProposalJson(credJson)
        assertEquals("cp-cred-2", credProposal.proposalId)
        assertTrue(credProposal.isCredentialGuide)
        assertFalse(credProposal.isFact)
        assertTrue(credProposal.isPending)

        val credPayload = credProposal.payload as RemoteContextProposalPayload.CredentialGuide
        assertEquals("gitcode_release_token", credPayload.alias)
        assertEquals("GitCode 双发代码与 Release 附件直传", credPayload.purpose)
        assertEquals(listOf("git push gitcode", "POST /api/v5/repos/releases"), credPayload.allowedActions)
        assertEquals("从用户环境变量 GITCODE_TOKEN 读取，严禁回显明文", credPayload.usageHint)
        assertTrue(credPayload.requireApproval)

        // List & resolve envelope parsing
        val listRespJson = """
            {
              "host_id": "wb-host-1",
              "thread_id": "thr-100",
              "pending_proposals": [$factJson, $credJson]
            }
        """.trimIndent()
        val listResp = ModelParsers.parseListContextProposalsJson(listRespJson)
        assertEquals("wb-host-1", listResp.hostId)
        assertEquals("thr-100", listResp.threadId)
        assertEquals(2, listResp.pendingProposals.size)
        assertTrue(listResp.pendingProposals[0].isFact)
        assertTrue(listResp.pendingProposals[1].isCredentialGuide)

        val resolveRespJson = """
            {
              "host_id": "wb-host-1",
              "thread_id": "thr-100",
              "proposal_id": "cp-fact-1",
              "resolved": true,
              "already_resolved": false,
              "pending_proposals": [$credJson]
            }
        """.trimIndent()
        val resolveResp = ModelParsers.parseResolveContextProposalJson(resolveRespJson)
        assertTrue(resolveResp.resolved)
        assertFalse(resolveResp.alreadyResolved)
        assertEquals("cp-fact-1", resolveResp.proposalId)
        assertEquals(1, resolveResp.pendingProposals.size)
        assertEquals("cp-cred-2", resolveResp.pendingProposals[0].proposalId)
    }

    @Test
    fun `RemoteCapabilities parses supportsContextProposals feature flag cleanly`() {
        val newHostJson = """
            {
              "host_id": "wb-new",
              "shared_workspace_id": "sws-1",
              "harnesses": ["Codex", "Agy"],
              "models_by_harness": { "Codex": ["gpt-5.4"] },
              "capabilities": {
                "allow_read_thread": true,
                "allow_resolve_approval": true
              },
              "features": ["thread_index_v1", "context_proposals_v1"]
            }
        """.trimIndent()
        val newCaps = ModelParsers.parseCapabilitiesJson(newHostJson)
        assertTrue(newCaps.supportsContextProposals)
        assertTrue(newCaps.supportsThreadIndex)
        assertTrue(newCaps.canApprove)
        assertTrue(newCaps.canReadThread)
        assertEquals("context_proposals_v1", RemoteCapabilities.FEATURE_CONTEXT_PROPOSALS_V1)

        val legacyHostJson = """
            {
              "host_id": "wb-old",
              "harnesses": ["Codex"],
              "models_by_harness": { "Codex": ["gpt-5.3"] },
              "capabilities": {
                "allow_read_thread": true,
                "allow_resolve_approval": true
              },
              "features": ["thread_index_v1"]
            }
        """.trimIndent()
        val legacyCaps = ModelParsers.parseCapabilitiesJson(legacyHostJson)
        assertFalse(legacyCaps.supportsContextProposals)
        assertTrue(legacyCaps.supportsThreadIndex)
        assertTrue(legacyCaps.canApprove)
    }
}
