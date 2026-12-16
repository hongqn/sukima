--------------------------- MODULE ViewerState ---------------------------
(***************************************************************************)
(* Concurrent TUI viewer state machine for sukima.                         *)
(*                                                                         *)
(* Models user actions (switch target, go back, switch tab, refresh)       *)
(* interleaved with out-of-order async background fetches (tab overview,   *)
(* diff prefetch, refresh after posting a comment).                        *)
(*                                                                         *)
(* Properties:                                                             *)
(*   NoCrossTargetCorruption: cached content for any tab always belongs    *)
(*     to the currently displayed target.                                  *)
(*   NoStaleRefreshOverwrite: a delayed older response for the same target *)
(*     and tab never overwrites a newer refresh generation.                *)
(*   NoOrphanLoading: whenever the active tab is marked loading, there is  *)
(*     a matching in-flight request that can resolve it (never stuck).     *)
(*                                                                         *)
(* Naive.cfg disables epoch/generation checks (must fail with a stale      *)
(* overwrite trace); Fixed.cfg enables them (must hold across all states). *)
(***************************************************************************)
EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS
    Targets,           \* e.g. {"t1", "t2"}
    Tabs,              \* e.g. {"overview", "diff"}
    MaxEpoch,          \* bound on target transitions
    MaxGen,            \* bound on per-tab refresh generations
    MaxHistory,        \* bound on navigation history stack
    CheckEpochAndGen   \* TRUE in sukima-core; FALSE in naive version

VARIABLES
    target,            \* currently displayed target
    tab,               \* currently active tab
    epoch,             \* monotonic target transition counter
    tabGen,            \* [Tabs -> 1..MaxGen] current generation per tab
    cache,             \* [Tabs -> "none" \cup [target: Targets, gen: 1..MaxGen]]
    loading,           \* [Tabs -> BOOLEAN] whether tab expects a fetch result
    inflight,          \* set of pending fetch requests
    history            \* sequence of previous targets

vars == <<target, tab, epoch, tabGen, cache, loading, inflight, history>>

EmptySlot == [present |-> FALSE, target |-> "none", gen |-> 0]
EmptyCache == [t \in Tabs |-> EmptySlot]
InitGen == [t \in Tabs |-> 1]
Req(ep, g, tg, tb) == [epoch |-> ep, gen |-> g, target |-> tg, tab |-> tb]
FilledSlot(tg, g) == [present |-> TRUE, target |-> tg, gen |-> g]

Init ==
    /\ target = "t1"
    /\ tab = "overview"
    /\ epoch = 1
    /\ tabGen = InitGen
    /\ cache = EmptyCache
    /\ loading = [t \in Tabs |-> TRUE]
    \* Initial load fetches active tab and prefetches secondary tabs in parallel.
    /\ inflight = { Req(1, 1, "t1", t) : t \in Tabs }
    /\ history = << >>

(* User switches to another target via linked-item overlay. *)
SwitchTarget(nextTarget) ==
    /\ nextTarget \in Targets
    /\ nextTarget # target
    /\ epoch < MaxEpoch
    /\ Len(history) < MaxHistory
    /\ target' = nextTarget
    /\ tab' = "overview"
    /\ epoch' = epoch + 1
    /\ tabGen' = InitGen
    /\ cache' = EmptyCache
    /\ loading' = [t \in Tabs |-> TRUE]
    /\ inflight' = inflight \cup { Req(epoch + 1, 1, nextTarget, t) : t \in Tabs }
    /\ history' = Append(history, target)

(* User presses Backspace to return to previous target. *)
GoBack ==
    /\ Len(history) > 0
    /\ epoch < MaxEpoch
    /\ LET prev == history[Len(history)] IN
       /\ target' = prev
       /\ tab' = "overview"
       /\ epoch' = epoch + 1
       /\ tabGen' = InitGen
       /\ cache' = EmptyCache
       /\ loading' = [t \in Tabs |-> TRUE]
       /\ inflight' = inflight \cup { Req(epoch + 1, 1, prev, t) : t \in Tabs }
       /\ history' = SubSeq(history, 1, Len(history) - 1)

(* User switches active tab (e.g. 1 Overview <-> 2 Diff). *)
SelectTab(nextTab) ==
    /\ nextTab \in Tabs
    /\ nextTab # tab
    /\ tab' = nextTab
    /\ UNCHANGED <<target, epoch, tabGen, cache, loading, inflight, history>>

(* User presses `r` (refresh) or posts a comment, revalidating the active tab
   in-place without wiping already-cached content. *)
RefreshActiveTab ==
    /\ tabGen[tab] < MaxGen
    /\ LET nextG == tabGen[tab] + 1 IN
       /\ tabGen' = [tabGen EXCEPT ![tab] = nextG]
       /\ loading' = [loading EXCEPT ![tab] = TRUE]
       /\ inflight' = inflight \cup { Req(epoch, nextG, target, tab) }
    /\ UNCHANGED <<target, tab, epoch, cache, history>>

(* Periodic background poll tick: silently revalidates the active tab once
   the previous fetch has settled, keeping cached content visible (zero flicker). *)
PollRefresh ==
    /\ cache[tab].present
    /\ ~loading[tab]
    /\ tabGen[tab] < MaxGen
    /\ LET nextG == tabGen[tab] + 1 IN
       /\ tabGen' = [tabGen EXCEPT ![tab] = nextG]
       /\ loading' = [loading EXCEPT ![tab] = TRUE]
       /\ inflight' = inflight \cup { Req(epoch, nextG, target, tab) }
    /\ UNCHANGED <<target, tab, epoch, cache, history>>

(* Any in-flight async fetch completes with a fresh payload (possibly out-of-order). *)
CompleteFetchOk(req) ==
    /\ req \in inflight
    /\ inflight' = inflight \ {req}
    /\ IF CheckEpochAndGen
         THEN IF req.epoch = epoch /\ req.gen = tabGen[req.tab]
                THEN /\ cache' = [cache EXCEPT ![req.tab] = FilledSlot(req.target, req.gen)]
                     /\ loading' = [loading EXCEPT ![req.tab] = FALSE]
                ELSE UNCHANGED <<cache, loading>>
         ELSE \* Naive mode: blindly applies any arriving response for req.tab
              /\ cache' = [cache EXCEPT ![req.tab] = FilledSlot(req.target, req.gen)]
              /\ loading' = [loading EXCEPT ![req.tab] = FALSE]
    /\ UNCHANGED <<target, tab, epoch, tabGen, history>>

(* Any in-flight async fetch fails transiently: preserves existing cached content
   so live polling never blanks the screen during an offline/rate-limit hiccup. *)
CompleteFetchErr(req) ==
    /\ req \in inflight
    /\ inflight' = inflight \ {req}
    /\ IF CheckEpochAndGen
         THEN IF req.epoch = epoch /\ req.gen = tabGen[req.tab]
                THEN /\ cache' = IF cache[req.tab].present
                                   THEN cache
                                   ELSE [cache EXCEPT ![req.tab] = FilledSlot(req.target, req.gen)]
                     /\ loading' = [loading EXCEPT ![req.tab] = FALSE]
                ELSE UNCHANGED <<cache, loading>>
         ELSE /\ cache' = [cache EXCEPT ![req.tab] = FilledSlot(req.target, req.gen)]
              /\ loading' = [loading EXCEPT ![req.tab] = FALSE]
    /\ UNCHANGED <<target, tab, epoch, tabGen, history>>

Next ==
    \/ \E t \in Targets : SwitchTarget(t)
    \/ GoBack
    \/ \E tb \in Tabs : SelectTab(tb)
    \/ RefreshActiveTab
    \/ PollRefresh
    \/ \E req \in inflight : CompleteFetchOk(req)
    \/ \E req \in inflight : CompleteFetchErr(req)

Spec == Init /\ [][Next]_vars

(* Safety invariants *)
NoCrossTargetCorruption ==
    \A tb \in Tabs :
        cache[tb].present => cache[tb].target = target

CacheGenBounded ==
    \A tb \in Tabs :
        cache[tb].present => cache[tb].gen <= tabGen[tb]

NoOrphanLoading ==
    \A tb \in Tabs :
        loading[tb] =>
            \E req \in inflight :
                req.epoch = epoch /\ req.gen = tabGen[tb] /\ req.target = target /\ req.tab = tb

(* Action safety property: within the same target epoch, a delayed older response
   never regresses a cached tab back to an earlier refresh generation. *)
NoStaleRefreshRegression ==
    [][\A tb \in Tabs :
        (epoch' = epoch /\ cache[tb].present /\ cache'[tb].present)
        => cache'[tb].gen >= cache[tb].gen]_vars

TypeOK ==
    /\ target \in Targets
    /\ tab \in Tabs
    /\ epoch \in 1..MaxEpoch
    /\ tabGen \in [Tabs -> 1..MaxGen]
    /\ loading \in [Tabs -> BOOLEAN]
    /\ Len(history) <= MaxHistory
=============================================================================
