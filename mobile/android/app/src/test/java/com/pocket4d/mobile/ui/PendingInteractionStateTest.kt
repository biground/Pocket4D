package com.pocket4d.mobile.ui

import com.pocket4d.mobile.data.InteractionCard
import com.pocket4d.mobile.data.InteractionPayload
import com.pocket4d.mobile.data.QuestionDetail
import com.pocket4d.mobile.data.QuestionOption
import com.pocket4d.mobile.data.QuestionPromptItem
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class PendingInteractionStateTest {

    @Test
    fun `pending dock strip hides completely when pending counts reach zero`() {
        val both = computePendingStripState(pendingApprovalsCount = 1, pendingQuestionsCount = 1, questionPromptCount = 3)
        assertTrue(both.visible)
        assertEquals(2, both.totalPendingCount)
        assertEquals("命令待批准 · 3 个问题待回答", both.summaryText)

        val onlyApproval = computePendingStripState(pendingApprovalsCount = 1, pendingQuestionsCount = 0)
        assertTrue(onlyApproval.visible)
        assertEquals("1 条命令待批准", onlyApproval.summaryText)

        val onlyQuestions = computePendingStripState(pendingApprovalsCount = 0, pendingQuestionsCount = 1, questionPromptCount = 3)
        assertTrue(onlyQuestions.visible)
        assertEquals("3 个问题待回答", onlyQuestions.summaryText)

        val cleared = computePendingStripState(pendingApprovalsCount = 0, pendingQuestionsCount = 0, questionPromptCount = 0)
        assertFalse(cleared.visible)
        assertEquals(0, cleared.totalPendingCount)
        assertEquals("", cleared.summaryText)
    }

    @Test
    fun `multi-question progress tracks single, multi, and free-text answers accurately`() {
        val detail = QuestionDetail(
            prompt = "",
            multiSelect = false,
            options = emptyList(),
            allowFreeText = true,
            multiline = false,
            freeTextPlaceholder = null,
            prompts = listOf(
                QuestionPromptItem(
                    id = "q1",
                    header = "发布渠道",
                    question = "先发布到哪里？",
                    isMultiSelect = false,
                    options = listOf(QuestionOption("beta", "内部灰度 APK", null)),
                    allowFreeText = false,
                    multiline = false,
                    freeTextPlaceholder = null,
                ),
                QuestionPromptItem(
                    id = "q2",
                    header = "构建优化",
                    question = "启用哪些优化？",
                    isMultiSelect = true,
                    options = listOf(
                        QuestionOption("baseline", "Baseline Profile", null),
                        QuestionOption("strict-md", "Markdown 单测", null),
                    ),
                    allowFreeText = false,
                    multiline = false,
                    freeTextPlaceholder = null,
                ),
                QuestionPromptItem(
                    id = "q3",
                    header = "补充说明",
                    question = "真机验收最关注？",
                    isMultiSelect = false,
                    options = listOf(QuestionOption("swipe", "左滑", null)),
                    allowFreeText = true,
                    multiline = false,
                    freeTextPlaceholder = "补充备注",
                ),
            ),
        )
        val card = InteractionCard(
            id = "iq-1",
            relatedToolId = null,
            title = "多题确认",
            summary = "3 个问题",
            payload = InteractionPayload.Question(detail),
            resolutionLabel = null,
        )
        val questions = normalizeQuestionDetail(card, detail)
        assertEquals(3, questions.size)

        val selected = mutableMapOf<String, Set<String>>("q1" to setOf("beta"))
        val custom = mutableMapOf<String, String>()

        assertTrue(MultiQuestionProgress.isAnswered("q1", selected, custom))
        assertFalse(MultiQuestionProgress.isAnswered("q2", selected, custom))
        assertEquals(1, MultiQuestionProgress.answeredCount(questions, selected, custom))
        assertEquals(1, MultiQuestionProgress.firstUnansweredIndex(questions, selected, custom))

        // Answer q2 with multi-select and q3 with free-text note only
        selected["q2"] = setOf("baseline", "strict-md")
        custom["q3"] = "先核对左滑阻尼与宽表格"

        assertEquals(3, MultiQuestionProgress.answeredCount(questions, selected, custom))
        assertEquals(-1, MultiQuestionProgress.firstUnansweredIndex(questions, selected, custom))
    }
}
