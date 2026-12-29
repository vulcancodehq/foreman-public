---- MODULE LaneLifecycle ----
EXTENDS Naturals, FiniteSets

CONSTANTS ReviewRetriggers, RetainSurvivorLeases, EnforceSpawnAttempted, RevokeOnLeave,
          PersistLocalRevocations, PersistDepartingProcesses
VARIABLES lane, processes, auth, pr, daemonUp

vars == <<lane, processes, auth, pr, daemonUp>>
Pids == 1..2
MaybePid == 0..2
PreRunning == {"Starting", "Resuming"}
LiveStates == PreRunning \cup {"Running"}
ParkableStates == {"Running", "Resuming"}
Checks == {"None", "Running", "Success", "Failed"}
Reviews == {"None", "ChangesRequested", "Approved"}
ArmOutcomes == {"Armed", "CleanDirectMerged"}
Disarms == {"None", "Deliberate", "Lane", "HandedBack"}
EnforceDisarm == TRUE
RequireArmToPark == TRUE
QueueRevocationOnPark == TRUE
StoreOwedArm == TRUE
StoreTokenDigest == TRUE
NonDeparting == processes.alivePids \ processes.departingPids
StartInFlight == processes.phase \in {"Marked", "Spawned"}
Eligible == lane.state \in ParkableStates /\ processes.phase # "Interrupted"
Serving == daemonUp /\ UNCHANGED daemonUp

LaneTargets == [Starting |-> {"Running", "Exited", "Retired"},
    Running |-> {"ParkedArmed", "Exited", "Merged", "Retired"},
    ParkedArmed |-> {"Resuming", "Exited", "Merged", "Retired"},
    Resuming |-> {"Running", "ParkedArmed", "Exited", "Merged", "Retired"},
    Exited |-> {"Resuming", "Merged", "Retired"},
    Merged |-> {"Retired"}, Retired |-> {}]

Init ==
    /\ daemonUp = TRUE
    /\ lane = [state |-> "Starting", retirement |-> "None", spawnAttempted |-> FALSE,
               persistedPid |-> 0, capabilityId |-> 0, boundPr |-> 0, resumedFrom |-> "None",
               settleMerge |-> FALSE]
    /\ processes = [generation |-> 0, phase |-> "Idle", spawnedChild |-> FALSE,
                    notSpawnedProof |-> FALSE, alivePids |-> {}, watchedPids |-> {},
                    departingPids |-> {}, autoParked |-> FALSE,
                    portLeaseHeld |-> {}, tmpdirHeld |-> {}]
    /\ auth = [issued |-> {}, expired |-> {}, registered |-> {}, stored |-> {}, remembered |-> {},
               localRevoked |-> {}, durablyRevoked |-> {}, unsavedRevocations |-> {}]
    /\ pr = [prState |-> "None", issueClosed |-> FALSE, mergedToDefault |-> FALSE, mergeEvidence |-> FALSE, pairReviewCheck |-> "None", reviewState |-> "None",
             autoMergeState |-> "None", autoArmPending |-> FALSE, cleanObserved |-> FALSE,
             disarm |-> "None"]

TypeOK ==
    /\ daemonUp \in BOOLEAN
    /\ lane \in [state: DOMAIN LaneTargets, retirement: {"None", "Closed", "WithoutProcess"},
                 spawnAttempted: BOOLEAN, persistedPid: MaybePid, capabilityId: MaybePid, boundPr: 0..1,
                 resumedFrom: {"None", "ParkedArmed", "Exited"}, settleMerge: BOOLEAN]
    /\ processes \in [generation: MaybePid, phase: {"Idle", "Marked", "Spawned", "Interrupted"},
                      spawnedChild: BOOLEAN, notSpawnedProof: BOOLEAN,
                      alivePids: SUBSET Pids, watchedPids: SUBSET Pids, departingPids: SUBSET Pids,
                      autoParked: BOOLEAN, portLeaseHeld: SUBSET Pids, tmpdirHeld: SUBSET Pids]
    /\ auth \in [issued: SUBSET Pids, expired: SUBSET Pids, registered: SUBSET Pids,
                 stored: SUBSET Pids, remembered: SUBSET Pids, localRevoked: SUBSET Pids, durablyRevoked: SUBSET Pids,
                 unsavedRevocations: SUBSET Pids]
    /\ pr \in [prState: {"None", "Open", "Merged", "Closed"}, issueClosed: BOOLEAN, mergedToDefault: BOOLEAN, mergeEvidence: BOOLEAN,
               pairReviewCheck: Checks,
               reviewState: Reviews, autoMergeState: ArmOutcomes \cup {"None"},
               autoArmPending: BOOLEAN, cleanObserved: BOOLEAN, disarm: Disarms]

MergeSettlesLane == pr.prState = "Merged" /\ (lane.boundPr = 1 \/ pr.issueClosed \/ pr.mergedToDefault)

DisarmStands == pr.disarm \in {"Deliberate", "Lane"}

Unexpired(p) == p \in auth.issued \ auth.expired

\* Durably revoked: the broker has confirmed it, or SQLite holds it until the broker does.
Revoke(p) ==
    IF RevokeOnLeave /\ Unexpired(p)
    THEN [auth EXCEPT !.registered = @ \ {p}, !.stored = @ \ {p},
                      !.localRevoked = @ \cup {p}, !.durablyRevoked = @ \cup {p}]
    ELSE auth

\* Without the queue, a revocation still owed to the broker is lost when the daemon stops (#1953).
RevokeOnPark(p) ==
    LET revoked == Revoke(p) IN
    IF QueueRevocationOnPark THEN revoked
    ELSE [revoked EXCEPT !.durablyRevoked = auth.durablyRevoked,
                         !.unsavedRevocations = @ \cup (revoked.durablyRevoked \ auth.durablyRevoked)]

DropProcesses(pids) ==
    [processes EXCEPT !.alivePids = @ \ pids, !.watchedPids = @ \ pids,
        !.departingPids = @ \ pids, !.portLeaseHeld = @ \ pids, !.tmpdirHeld = @ \ pids]

RestoreDepartures(recovered) ==
    IF daemonUp THEN recovered
    ELSE LET reattached == IF PersistDepartingProcesses THEN recovered.departingPids ELSE {} IN
         [recovered EXCEPT !.watchedPids = @ \cup reattached,
                           !.portLeaseHeld = @ \cup (processes.portLeaseHeld \cap reattached),
                           !.autoParked = @ \/ reattached # {}]

FinishLane(to, retirement, stopped, proof) ==
    LET bindings == CASE to = "Merged" -> {1}
                      [] to = "Exited" /\ MergeSettlesLane -> {1}
                      [] to = "Exited" /\ pr.prState = "Open" -> {lane.boundPr, 1}
                      [] OTHER -> {lane.boundPr}
    IN
    /\ \E number \in bindings :
         lane' = [lane EXCEPT !.state = to, !.persistedPid = 0, !.retirement = retirement, !.boundPr = number,
                              !.settleMerge = to = "Exited" /\ MergeSettlesLane]
    /\ processes' = RestoreDepartures(
         [DropProcesses(stopped) EXCEPT !.phase = "Idle", !.notSpawnedProof = proof,
                                       !.portLeaseHeld = IF daemonUp THEN @ ELSE {}])
    /\ auth' = Revoke(lane.capabilityId)

SettleStart(stopped, proof, restorePark) ==
    IF lane.state = "Starting" /\ lane.persistedPid = 0
         /\ (~lane.spawnAttempted \/ proof \/ ~EnforceSpawnAttempted)
    THEN FinishLane("Retired", "WithoutProcess", stopped, proof)
    ELSE FinishLane(IF lane.state = "Resuming" /\ restorePark THEN "ParkedArmed" ELSE "Exited",
                    "None", stopped, proof)

Rollback(stopped, proof) == SettleStart(stopped, proof, lane.resumedFrom = "ParkedArmed")
SettleInterrupted(stopped) == SettleStart(stopped, FALSE, lane.boundPr = 1)

BeginResume ==
    LET p == lane.capabilityId IN
    /\ Serving /\ lane.state \in {"ParkedArmed", "Exited"} /\ ~lane.settleMerge
    /\ pr.prState \notin {"Merged", "Closed"} /\ processes.generation < 2
    /\ lane' = [lane EXCEPT !.state = "Resuming", !.resumedFrom = lane.state]
    /\ pr' = [pr EXCEPT !.cleanObserved = FALSE]
    /\ auth' = IF Unexpired(p)
               THEN [auth EXCEPT !.registered = @ \ {p}, !.stored = @ \ {p}, !.localRevoked = @ \cup {p}]
               ELSE auth
    /\ UNCHANGED processes

MarkSpawn ==
    LET p == processes.generation + 1 IN
    /\ p \in Pids /\ processes.phase = "Idle" /\ lane.persistedPid = 0
    /\ lane' = [lane EXCEPT !.spawnAttempted = TRUE, !.capabilityId = p]
    /\ processes' = [processes EXCEPT !.generation = p, !.phase = "Marked", !.notSpawnedProof = FALSE]
    /\ auth' = [auth EXCEPT !.issued = @ \cup {p}, !.registered = @ \cup {p},
                            !.stored = IF StoreTokenDigest THEN {p} ELSE {}]

Spawn ==
    LET p == processes.generation IN
    /\ processes.phase = "Marked" /\ lane.persistedPid = 0
    /\ processes' = [processes EXCEPT !.phase = "Spawned", !.spawnedChild = TRUE,
        !.alivePids = @ \cup {p}, !.portLeaseHeld = @ \cup {p}, !.tmpdirHeld = @ \cup {p}]
    /\ UNCHANGED <<lane, auth>>

Activate ==
    LET p == processes.generation IN
    /\ processes.phase = "Spawned"
    /\ lane' = [lane EXCEPT !.state = "Running", !.persistedPid = p]
    /\ processes' = [processes EXCEPT !.phase = "Idle", !.watchedPids = @ \cup {p}]
    /\ UNCHANGED auth

HoldInterrupted(p, recorded) ==
    LET held == IF daemonUp THEN processes.portLeaseHeld ELSE processes.portLeaseHeld \cap {p} IN
    /\ lane' = IF recorded THEN [lane EXCEPT !.persistedPid = p] ELSE lane
    /\ processes' = RestoreDepartures(
         [processes EXCEPT !.phase = "Interrupted", !.watchedPids = @ \cup {p},
             !.portLeaseHeld = IF RetainSurvivorLeases THEN held ELSE held \ {p},
             !.tmpdirHeld = IF RetainSurvivorLeases THEN @ ELSE @ \ {p}])
    /\ auth' = Revoke(lane.capabilityId)

StartStep ==
    /\ Serving /\ lane.state \in PreRunning /\ UNCHANGED pr
    /\ \/ MarkSpawn
       \/ Spawn
       \/ Activate
       \/ CASE processes.phase = "Idle" -> Rollback({}, FALSE)
            [] processes.phase = "Marked" -> Rollback({}, TRUE)
            [] processes.phase = "Spawned" ->
               \/ Rollback({processes.generation}, FALSE)
               \/ \E recorded \in BOOLEAN : HoldInterrupted(processes.generation, recorded)
            [] OTHER -> FALSE

GoDown ==
    /\ daemonUp
    /\ daemonUp' = FALSE
    /\ processes' = [processes EXCEPT !.watchedPids = {}]
    /\ auth' = [auth EXCEPT !.registered = {}, !.remembered = {}, !.unsavedRevocations = {},
                !.localRevoked = IF PersistLocalRevocations THEN @ ELSE {}]
    /\ pr' = [pr EXCEPT !.autoArmPending = @ /\ StoreOwedArm]

Suspend ==
    /\ ~StartInFlight /\ GoDown
    /\ lane' = IF processes.phase = "Interrupted"
               THEN [lane EXCEPT !.persistedPid = processes.generation]
               ELSE [lane EXCEPT !.settleMerge = FALSE]

CrashBeforeSpawn == processes.phase = "Marked" /\ GoDown /\ UNCHANGED lane

Recover ==
    /\ ~daemonUp /\ daemonUp' = TRUE
    /\ UNCHANGED pr
    /\ CASE lane.state \notin LiveStates ->
              /\ processes' = RestoreDepartures([processes EXCEPT !.portLeaseHeld = {}])
              /\ UNCHANGED <<lane, auth>>
         [] lane.persistedPid \in processes.alivePids ->
              IF lane.state = "Running"
              THEN /\ processes' = RestoreDepartures(
                        [processes EXCEPT !.watchedPids = {lane.persistedPid},
                                          !.portLeaseHeld = @ \cap {lane.persistedPid}])
                   /\ UNCHANGED <<lane, auth>>
              ELSE \/ HoldInterrupted(lane.persistedPid, TRUE)
                   \/ SettleInterrupted({lane.persistedPid})
         [] OTHER ->
              IF lane.state \in PreRunning THEN SettleInterrupted({lane.persistedPid})
              ELSE FinishLane("Exited", "None", {lane.persistedPid}, FALSE)

\* The stored exit event turns a lane's own disarm into a hand-back.
ExitProcess(p, failed) ==
    /\ p \in processes.alivePids
    /\ pr' = IF daemonUp /\ ~failed /\ lane.state = "Running" /\ p \notin processes.departingPids
                /\ pr.disarm = "Lane"
             THEN [pr EXCEPT !.disarm = "HandedBack"] ELSE pr
    /\ IF ~daemonUp
       THEN /\ processes' = [processes EXCEPT !.alivePids = @ \ {p}, !.departingPids = @ \ {p}]
            /\ UNCHANGED <<lane, auth>>
       ELSE /\ ~StartInFlight /\ p \in processes.watchedPids
            /\ IF p \in processes.departingPids
               THEN IF failed /\ ~processes.autoParked
                              /\ lane.state = "ParkedArmed" /\ p = lane.capabilityId
                    THEN FinishLane("Exited", "None", {p}, FALSE)
                    ELSE /\ processes' = DropProcesses({p})
                         /\ UNCHANGED <<lane, auth>>
               ELSE IF lane.state \in PreRunning THEN SettleInterrupted({p})
                    ELSE FinishLane("Exited", "None", {p}, FALSE)
    /\ UNCHANGED daemonUp

StopLane ==
    /\ Serving /\ ~StartInFlight /\ lane.state \in LiveStates \cup {"ParkedArmed"}
    /\ \/ IF lane.state \in PreRunning
          THEN SettleInterrupted(processes.alivePids)
          ELSE FinishLane("Exited", "None", processes.alivePids, FALSE)
       \/ /\ processes.alivePids # {}
          /\ auth' = Revoke(lane.capabilityId)
          /\ UNCHANGED <<lane, processes>>
    /\ UNCHANGED pr

RetireOrVerify(to) ==
    /\ Serving /\ ~StartInFlight /\ lane.state # "Retired" /\ ~lane.settleMerge
    /\ IF to = "Merged"
       THEN /\ MergeSettlesLane
            /\ lane.state \in ParkableStates \cup {"ParkedArmed", "Exited"}
       ELSE /\ lane.state # "Merged"
            /\ \/ ~pr.issueClosed
               \/ lane.boundPr = 1 /\ pr.prState = "Closed"
               \/ lane.state = "Exited" /\ pr.prState \in {"None", "Closed"}
    /\ FinishLane(to, IF to = "Retired" THEN "Closed" ELSE "None", processes.alivePids, FALSE)
    /\ UNCHANGED pr

\* The exit holds the attempt lock until it has settled the merge that it recorded.
SettleExit ==
    /\ Serving /\ lane.settleMerge
    /\ FinishLane("Merged", "None", processes.alivePids, FALSE)
    /\ UNCHANGED pr

GeneralRpc(p, signed) ==
    /\ Unexpired(p) /\ p = lane.capabilityId /\ lane.state \in LiveStates
    /\ p \notin auth.localRevoked /\ (p \in auth.registered \cup auth.stored \/ signed)

\* The first call after a restart matches the digest in the lane's row and registers the token (#2010).
RegisterStored(p) ==
    /\ Serving /\ p \notin auth.registered /\ p \in auth.stored /\ GeneralRpc(p, FALSE)
    /\ auth' = [auth EXCEPT !.registered = @ \cup {p}]
    /\ UNCHANGED <<lane, processes, pr>>

ParkRpc(p, number, signed) ==
    /\ \/ GeneralRpc(p, signed) /\ Eligible /\ lane.boundPr \in {0, number}
       \/ Unexpired(p) /\ p = lane.capabilityId /\ lane.state = "ParkedArmed"
          /\ lane.boundPr = number /\ (p \in auth.remembered \/ signed)

Expire(p) ==
    /\ Unexpired(p)
    /\ auth' = [auth EXCEPT !.expired = @ \cup {p}, !.registered = @ \ {p}, !.stored = @ \ {p},
                !.remembered = @ \ {p},
                !.localRevoked = @ \ {p}, !.durablyRevoked = @ \ {p}, !.unsavedRevocations = @ \ {p}]
    /\ UNCHANGED <<lane, processes, pr, daemonUp>>

SendUnsavedRevocations ==
    /\ Serving /\ auth.unsavedRevocations # {}
    /\ auth' = [auth EXCEPT !.durablyRevoked = @ \cup auth.unsavedRevocations, !.unsavedRevocations = {}]
    /\ UNCHANGED <<lane, processes, pr>>

Park(automatic) ==
    /\ lane' = [lane EXCEPT !.state = "ParkedArmed", !.boundPr = 1, !.persistedPid = 0]
    /\ processes' = [processes EXCEPT !.departingPids = processes.alivePids,
                       !.autoParked = IF NonDeparting = {} THEN @ ELSE automatic]
    /\ auth' = [RevokeOnPark(lane.capabilityId) EXCEPT !.remembered = @ \cup
        (auth.registered \cap {lane.capabilityId})]

\* The guard reads GitHub on entry only. Disarm stays enabled for a parked lane, and a resume rollback
\* restores ParkedArmed through SettleStart without reading the arm again. A merged pull request
\* settles the lane, and the request that names it is the merge evidence.
ManualPark(founder) ==
    /\ Serving /\ Eligible /\ ~StartInFlight
    /\ (founder \/ (\E p \in Pids, signed \in BOOLEAN : ParkRpc(p, 1, signed)))
    /\ \/ /\ pr.prState = "Open" /\ (pr.autoMergeState = "Armed" \/ ~RequireArmToPark)
          /\ Park(FALSE) /\ UNCHANGED pr
       \/ /\ pr.prState = "Merged" \/ pr.autoMergeState = "CleanDirectMerged"
          /\ FinishLane("Merged", "None", processes.alivePids, FALSE)
          /\ pr' = [pr EXCEPT !.mergeEvidence = TRUE]

RetryPark ==
    /\ daemonUp /\ lane.state = "ParkedArmed"
    /\ \E p \in Pids, signed \in BOOLEAN : ParkRpc(p, 1, signed)
    /\ UNCHANGED vars

ObservePull(to) ==
    /\ Serving
    /\ IF to = "Open"
       THEN pr.prState \in {"None", "Closed"}
       ELSE pr.prState = "Open" /\ (pr.autoMergeState # "CleanDirectMerged" \/ to = "Merged")
    /\ \E toDefault \in IF to = "Merged" THEN BOOLEAN ELSE {FALSE} :
         pr' = [pr EXCEPT !.prState = to, !.autoArmPending = FALSE, !.cleanObserved = FALSE,
             !.mergedToDefault = toDefault,
             !.mergeEvidence = to = "Merged" /\ (lane.boundPr = 1 \/ pr.issueClosed \/ toDefault),
             !.autoMergeState = IF to = "Open" THEN "None" ELSE @]
    /\ UNCHANGED <<lane, processes, auth>>

ObserveIssue(closed) ==
    /\ Serving /\ pr.issueClosed # closed
    /\ pr' = [pr EXCEPT !.issueClosed = closed, !.mergeEvidence = @ \/ (closed /\ pr.prState = "Merged")]
    /\ UNCHANGED <<lane, processes, auth>>

BindExitedPull ==
    /\ Serving /\ pr.prState = "Open" /\ lane.state = "Exited" /\ lane.boundPr = 0
    /\ lane' = [lane EXCEPT !.boundPr = 1]
    /\ UNCHANGED <<pr, processes, auth>>

\* The obligation uses the observation, independently of dispatch (#1810).
ObserveVerification(check, review, checkPassed) ==
    LET cleared == pr.reviewState = "ChangesRequested" /\ review # "ChangesRequested" IN
    /\ Serving /\ pr.prState = "Open"
    /\ pr' = [pr EXCEPT !.pairReviewCheck = check, !.reviewState = review,
        !.autoArmPending = @ \/ checkPassed \/ (ReviewRetriggers /\ cleared /\ check = "Success"),
        !.cleanObserved = check = "Success" /\ review = "Approved" /\ (@ \/ (Eligible /\ (checkPassed \/ cleared)))]
    /\ UNCHANGED <<lane, processes, auth>>

ObserveCheck(check) == ObserveVerification(check, pr.reviewState, check = "Success")
ObserveReview(review) == ObserveVerification(pr.pairReviewCheck, review, FALSE)

\* GitHub changes auto-merge whether or not foremand is running.
Disarm(byLane) ==
    /\ pr.prState = "Open" /\ pr.autoMergeState = "Armed"
    /\ byLane => lane.state = "Running" /\ NonDeparting # {}
    /\ pr' = [pr EXCEPT !.autoMergeState = "None", !.disarm = IF byLane THEN "Lane" ELSE "Deliberate"]
    /\ UNCHANGED <<lane, processes, auth, daemonUp>>

\* Foreman's own command also binds the PR. An arm on GitHub, or a failed write, leaves it unbound.
ArmOnRequest ==
    /\ pr.prState = "Open" /\ pr.disarm # "None"
    /\ pr' = [pr EXCEPT !.autoMergeState = "Armed", !.disarm = "None"]
    /\ \E number \in IF daemonUp /\ lane.state \in ParkableStates \cup {"ParkedArmed", "Exited"}
                      THEN {lane.boundPr, 1} ELSE {lane.boundPr} :
         lane' = [lane EXCEPT !.boundPr = number]
    /\ UNCHANGED <<processes, auth, daemonUp>>

DispatchArm ==
    /\ Serving /\ pr.autoArmPending
    /\ IF pr.prState = "Open" /\ Eligible /\ pr.reviewState # "ChangesRequested"
             /\ pr.pairReviewCheck # "Failed" /\ pr.autoMergeState # "CleanDirectMerged"
             /\ (~DisarmStands \/ ~EnforceDisarm)
       THEN /\ ~StartInFlight
            /\ \E outcome \in ArmOutcomes :
                 /\ pr.autoMergeState = "None" \/ outcome = "Armed"
                 /\ pr' = [pr EXCEPT !.autoArmPending = FALSE, !.autoMergeState = outcome,
                             !.disarm = IF DisarmStands THEN @ ELSE "None"]
                 /\ Park(TRUE)
       ELSE /\ pr' = [pr EXCEPT !.autoArmPending = FALSE]
            /\ UNCHANGED <<lane, processes, auth>>

Terminal == lane.state = "Retired" /\ UNCHANGED vars

Next ==
    \/ StartStep \/ Suspend \/ CrashBeforeSpawn \/ Recover \/ DispatchArm \/ ArmOnRequest
    \/ \E byLane \in BOOLEAN : Disarm(byLane)
    \/ BeginResume \/ SettleExit \/ StopLane \/ RetryPark \/ BindExitedPull \/ SendUnsavedRevocations \/ Terminal
    \/ \E p \in Pids : Expire(p) \/ RegisterStored(p) \/ (\E failed \in BOOLEAN : ExitProcess(p, failed))
    \/ \E founder \in BOOLEAN : ManualPark(founder)
    \/ \E to \in {"Merged", "Retired"} : RetireOrVerify(to)
    \/ \E to \in {"Open", "Closed", "Merged"} : ObservePull(to)
    \/ \E closed \in BOOLEAN : ObserveIssue(closed)
    \/ \E check \in Checks \ {"None"} : ObserveCheck(check)
    \/ \E review \in Reviews : ObserveReview(review)

Spec == Init /\ [][Next]_vars /\ WF_vars(StartStep) /\ WF_vars(Recover) /\ WF_vars(DispatchArm)
        /\ WF_vars(SettleExit)

ValidTransition == lane.state' = lane.state \/ lane.state' \in LaneTargets[lane.state]
ValidStateTransition == [][ValidTransition]_vars

\* Constrains the entry step, not the parked state, which a later disarm leaves in place.
ParkEntersArmed ==
    [][lane.state = "Running" /\ lane'.state = "ParkedArmed" => pr'.autoMergeState # "None"]_vars

\* Evidence is recorded with the observations, independently of what an exit binds.
MergeNeedsEvidence ==
    pr.prState = "Merged" /\ (lane.boundPr = 1 \/ lane.state = "Merged") => pr.mergeEvidence
ExitAfterMergeSettles == lane.settleMerge ~> (lane.state = "Merged" \/ ~daemonUp)

NoConcurrentProcessesPerLane == Cardinality(NonDeparting) <= 1

NoLeasedResourceFreedWhileAlive ==
    processes.alivePids \subseteq (processes.portLeaseHeld \cap processes.tmpdirHeld)

AliveProcessAlwaysTrackedWhenDaemonUp ==
    daemonUp =>
        /\ processes.departingPids \subseteq processes.watchedPids
        /\ processes.alivePids \subseteq
             (IF processes.phase = "Spawned" THEN processes.watchedPids \cup {processes.generation}
              ELSE processes.watchedPids)
        /\ (NonDeparting \subseteq {lane.persistedPid}
            \/ (processes.phase \in {"Spawned", "Interrupted"} /\ NonDeparting = {processes.generation}))

NoUnchargedRetirementWithSpawnedProcess ==
    lane.retirement = "WithoutProcess" =>
        /\ (~lane.spawnAttempted \/ processes.notSpawnedProof)
        /\ ~processes.spawnedChild /\ processes.alivePids = {} /\ lane.persistedPid = 0

RevokedCapFailClosed ==
    /\ (auth.registered \cup auth.stored)
         \cap (auth.durablyRevoked \cup auth.expired \cup processes.departingPids) = {}
    /\ auth.remembered \cap auth.expired = {}
    /\ \A p \in auth.registered \cup auth.stored :
           p = lane.capabilityId /\ lane.state \in LiveStates /\ processes.phase # "Interrupted"
    /\ daemonUp => \A p \in Pids, signed \in BOOLEAN :
         /\ GeneralRpc(p, signed) =>
              p \notin auth.durablyRevoked \cup processes.departingPids
              /\ lane.state \in LiveStates /\ processes.phase # "Interrupted"
         /\ p \in auth.durablyRevoked =>
              \A number \in Pids : ParkRpc(p, number, signed) =
                  (Unexpired(p) /\ p = lane.capabilityId /\ lane.state = "ParkedArmed"
                   /\ lane.boundPr = number /\ (p \in auth.remembered \/ signed))

\* A daemon that lost its registrations still recognizes a live lane's token without a signing key.
SurvivingLaneAuthenticates ==
    LET p == lane.capabilityId IN
    (daemonUp /\ lane.state \in LiveStates /\ Unexpired(p)
     /\ p \notin auth.localRevoked \cup auth.durablyRevoked) => GeneralRpc(p, FALSE)

ParkedCapRevocationSurvivesRestart ==
    lane.state = "ParkedArmed" /\ Unexpired(lane.capabilityId) =>
        lane.capabilityId \in auth.durablyRevoked \cup auth.unsavedRevocations

DisarmHoldsUntilArmedOnRequest == DisarmStands => pr.autoMergeState = "None"

Clean == pr.pairReviewCheck = "Success" /\ pr.reviewState = "Approved"

\* The commit that stores a qualifying observation also stores the arm it owes (#1966).
OwedArmSurvivesRestart ==
    (Eligible /\ pr.prState = "Open" /\ Clean /\ pr.cleanObserved /\ ~DisarmStands
     /\ pr.autoMergeState = "None") => pr.autoArmPending

NoStrandedCleanPr ==
    (daemonUp /\ Eligible /\ pr.prState = "Open" /\ Clean /\ pr.cleanObserved /\ ~DisarmStands) ~>
    (lane.state \in {"ParkedArmed", "Merged", "Retired", "Exited"} \/ pr.prState # "Open"
     \/ pr.autoMergeState # "None" \/ DisarmStands \/ ~daemonUp \/ ~Eligible \/ ~Clean)
====
