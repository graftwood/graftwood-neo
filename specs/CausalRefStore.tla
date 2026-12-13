--------------------------- MODULE CausalRefStore ---------------------------
EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS
    Refs,           \* Set of branch names (e.g., {"main", "feat1", "feat2"})
    MaxSeq,         \* Bound on versions per ref for finite model checking
    RetainRecent    \* Grace window of recent versions retained during GC

VARIABLES
    blobStore,      \* Set of durable immutable pack IDs in BlobStore
    refSeq,         \* Function [Refs -> 0..MaxSeq]: current head sequence per ref
    covers,         \* Set of records [ref, level, startSeq, endSeq, pack]
    activeLeases,   \* Set of pack IDs pinned by in-flight client fetches
    nextPackId      \* Monotonic pack ID allocator

vars == <<blobStore, refSeq, covers, activeLeases, nextPackId>>

TypeOK ==
    /\ blobStore \subseteq Nat
    /\ refSeq \in [Refs -> 0..MaxSeq]
    /\ activeLeases \subseteq blobStore
    /\ nextPackId \in Nat

Init ==
    /\ blobStore = {}
    /\ refSeq = [r \in Refs |-> 0]
    /\ covers = {}
    /\ activeLeases = {}
    /\ nextPackId = 1

\* Action 1: Successful push (writes L0 pack to blobStore BEFORE committing ref CAS).
PushCommit(r) ==
    /\ refSeq[r] < MaxSeq
    /\ LET newSeq == refSeq[r] + 1
           pid == nextPackId
       IN /\ blobStore' = blobStore \cup {pid}
          /\ refSeq' = [refSeq EXCEPT ![r] = newSeq]
          /\ covers' = covers \cup {[ref |-> r, level |-> 0, startSeq |-> newSeq, endSeq |-> newSeq, pack |-> pid]}
          /\ nextPackId' = nextPackId + 1
          /\ UNCHANGED activeLeases

\* Action 2: Crashed push (leaves an orphaned pack in blobStore without updating metadata).
PushCrash ==
    /\ nextPackId <= MaxSeq * 4
    /\ blobStore' = blobStore \cup {nextPackId}
    /\ nextPackId' = nextPackId + 1
    /\ UNCHANGED <<refSeq, covers, activeLeases>>

\* Action 3: Background compaction creates a higher-level cover spanning [s..e].
CompactRange(r, lvl, s, e) ==
    /\ lvl \in 1..2
    /\ s >= 1 /\ e <= refSeq[r] /\ s < e
    /\ \A k \in s..e : \E c \in covers : c.ref = r /\ c.startSeq <= k /\ c.endSeq >= k
    /\ ~\E c \in covers : c.ref = r /\ c.level = lvl /\ c.startSeq = s /\ c.endSeq = e
    /\ LET pid == nextPackId
       IN /\ blobStore' = blobStore \cup {pid}
          /\ covers' = covers \cup {[ref |-> r, level |-> lvl, startSeq |-> s, endSeq |-> e, pack |-> pid]}
          /\ nextPackId' = nextPackId + 1
          /\ UNCHANGED <<refSeq, activeLeases>>

\* Action 4: Safe GC deletes a strictly superseded cover beyond RetainRecent and unreferenced blobs.
GcPruneCover(c) ==
    /\ c \in covers
    /\ c.pack \notin activeLeases
    /\ c.endSeq + RetainRecent <= refSeq[c.ref]
    /\ \E higher \in covers :
         higher.ref = c.ref /\ higher.level > c.level
         /\ higher.startSeq <= c.startSeq /\ higher.endSeq >= c.endSeq
    /\ LET remainingCovers == covers \ {c}
           livePacks == {x.pack : x \in remainingCovers} \cup activeLeases
       IN /\ covers' = remainingCovers
          /\ blobStore' = blobStore \cap livePacks
          /\ UNCHANGED <<refSeq, activeLeases, nextPackId>>

\* Action 5: Safe GC reclaims orphaned blobs from crashed pushes.
GcOrphan(pid) ==
    /\ pid \in blobStore
    /\ pid \notin activeLeases
    /\ ~\E c \in covers : c.pack = pid
    /\ blobStore' = blobStore \ {pid}
    /\ UNCHANGED <<refSeq, covers, activeLeases, nextPackId>>

Next ==
    \/ \E r \in Refs : PushCommit(r)
    \/ PushCrash
    \/ \E r \in Refs, lvl \in 1..2, s \in 1..MaxSeq, e \in 1..MaxSeq : CompactRange(r, lvl, s, e)
    \/ \E c \in covers : GcPruneCover(c)
    \/ \E pid \in blobStore : GcOrphan(pid)

\* Safety Invariant 1: Every live cover references a pack that exists in blobStore.
CausalClosure ==
    \A c \in covers : c.pack \in blobStore

\* Safety Invariant 2: Every version 1..refSeq[r] of every ref is covered by at least one live cover.
CoverCompleteness ==
    \A r \in Refs : \A k \in 1..refSeq[r] :
        \E c \in covers : c.ref = r /\ c.startSeq <= k /\ c.endSeq >= k

\* Safety Invariant 3: No active fetch lease ever points to a deleted pack.
SafeGcNoDanglingLeases ==
    activeLeases \subseteq blobStore

Spec == Init /\ [][Next]_vars

=============================================================================
