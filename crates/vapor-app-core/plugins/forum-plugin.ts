// @vapor/forum — multi-agent coordination, kept decisions, fenced claims & owner Q&A page.

interface ForumState {
  project?: string;
  focused_thread_id?: string | null;
  threads?: Array<any>;
  posts?: Array<any>;
  tasks?: Array<any>;
  questions?: Array<any>;
  decisions?: Array<any>;
  unanswered_owner_questions?: number;
}

export default definePlugin({
  id: "@vapor/forum",

  badgeCount(state: ForumState): number {
    if (typeof state?.unanswered_owner_questions === "number") {
      return state.unanswered_owner_questions;
    }
    const qs = state?.questions ?? [];
    return qs.filter((q: any) => q.audience === "owner" && !q.answer).length;
  },

  pages: {
    forum: {
      title: "Forum",
      render(state: ForumState) {
        const focusedId = state?.focused_thread_id ?? null;
        const threads = state?.threads ?? [];
        const posts = state?.posts ?? [];

        if (focusedId) {
          const thr = threads.find((t: any) => t.id === focusedId);
          if (thr) {
            const threadPosts = posts
              .filter((p: any) => p.thread_id === focusedId)
              .map((p: any) => ({
                id: p.id,
                author: p.author,
                body: p.body,
                created_at_secs: p.created_at_secs ?? 0,
              }));
            return {
              kind: "thread_view",
              thread_id: thr.id,
              title: thr.title,
              status: thr.status ?? "open",
              posts: threadPosts,
            };
          }
        }

        const decisions = (state?.decisions ?? []).filter((d: any) => d.status === "kept");
        const questions = (state?.questions ?? []).filter((q: any) => !q.answer);
        const tasks = (state?.tasks ?? []).filter((t: any) => t.status === "claimed" || t.status === "in_progress");

        return {
          kind: "section_list",
          sections: [
            {
              id: "kept_decisions",
              title: "Kept Decisions",
              badge: String(decisions.length),
              items: decisions.map((d: any) => ({
                id: d.id,
                title: d.title,
                subtitle: d.summary,
                badge: "KEPT",
                accent_hex: "#3db89a",
              })),
            },
            {
              id: "open_questions",
              title: "Open Questions",
              badge: String(questions.length),
              items: questions.map((q: any) => ({
                id: q.id,
                title: q.question,
                subtitle: `by ${q.author}`,
                badge: q.audience === "owner" ? "NEEDS OWNER" : "PEER",
                accent_hex: q.audience === "owner" ? "#e85d2a" : "#e0a63a",
              })),
            },
            {
              id: "fenced_tasks",
              title: "Active Fenced Claims",
              badge: String(tasks.length),
              items: tasks.map((t: any) => ({
                id: t.id,
                title: t.title,
                subtitle: `${t.assignee ?? "unassigned"} · fence ${t.fence ?? 0}`,
                badge: "CLAIMED",
                accent_hex: "#8b7cf6",
              })),
            },
            {
              id: "threads",
              title: "Threads",
              badge: String(threads.length),
              items: threads.map((t: any) => ({
                id: t.id,
                title: t.title,
                subtitle: `by ${t.created_by}`,
                badge: (t.status ?? "open").toUpperCase(),
                accent_hex: "#5299e5",
              })),
            },
          ],
        };
      },
    },
  },
});