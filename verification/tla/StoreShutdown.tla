---- MODULE StoreShutdown ----
EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS QueueCap, Clients, ReserveManyOnShutdown, DrainAfterShutdown,
          AllowWriterPanic, PanicStopsExec, DrainAfterPanic
ASSUME /\ QueueCap \in Nat /\ QueueCap > 0
       /\ \A c \in Clients : c \in Nat /\ c # 0

VARIABLES client, queue, admitted, writer, shutdown
vars == <<client, queue, admitted, writer, shutdown>>

ShutdownCommand == 0
NoExec == 0
ShutdownStates == {"Open", "Closing", "Draining", "Joining", "Done"}
ClientStates == {"Idle", "AcquiringSlot", "HoldingSlot", "Sending", "Queued",
                 "DoneOk", "DoneErr", "Dropped"}
Holding == {c \in Clients : client[c] = "HoldingSlot"}
Sending == {c \in Clients : client[c] = "Sending"}
WriterSlotsUsed == Cardinality(Holding \cup Sending \cup
    {c \in Clients : client[c] = "Queued" /\ c # writer.exec})
ChannelReserved == shutdown.reserved + Cardinality(Sending) +
    (IF ReserveManyOnShutdown THEN Cardinality(Holding) ELSE 0)
ChannelFree == QueueCap - Len(queue) - ChannelReserved
ShutdownSlots == IF ReserveManyOnShutdown THEN QueueCap ELSE 1

Init ==
    /\ client = [c \in Clients |-> "Idle"]
    /\ queue = <<>>
    /\ admitted = {}
    /\ writer = [exec |-> NoExec, slotsClosed |-> FALSE, rxClosed |-> FALSE,
                 reply |-> "None", panicked |-> FALSE, exited |-> FALSE,
                 checkpointDone |-> FALSE, executedAfterCheckpoint |-> FALSE,
                 executedAfterPanic |-> FALSE]
    /\ shutdown = [state |-> "Open", active |-> FALSE, waiting |-> FALSE,
                   reserved |-> 0, readerPoolClosed |-> FALSE, joinStarted |-> FALSE]

TypeOK ==
    /\ client \in [Clients -> ClientStates]
    /\ queue \in Seq(Clients \cup {ShutdownCommand})
    /\ admitted \subseteq Clients
    /\ writer \in [exec : Clients \cup {NoExec}, slotsClosed : BOOLEAN, rxClosed : BOOLEAN,
                   reply : {"None", "Saved", "Ok", "Dropped"}, panicked : BOOLEAN,
                   exited : BOOLEAN, checkpointDone : BOOLEAN,
                   executedAfterCheckpoint : BOOLEAN, executedAfterPanic : BOOLEAN]
    /\ shutdown \in [state : ShutdownStates, active : BOOLEAN, waiting : BOOLEAN,
                     reserved : 0..ShutdownSlots, readerPoolClosed : BOOLEAN,
                     joinStarted : BOOLEAN]
    /\ ChannelFree >= 0
    /\ (ReserveManyOnShutdown \/ WriterSlotsUsed <= QueueCap)

BeginWrite(c) ==
    /\ client[c] = "Idle"
    /\ client' = [client EXCEPT ![c] =
        CASE writer.slotsClosed -> "DoneErr"
          [] ReserveManyOnShutdown /\ ChannelFree > 0 -> "Sending"
          [] OTHER -> "AcquiringSlot"]
    /\ UNCHANGED <<queue, admitted, writer, shutdown>>

AcquireWriterSlot(c) ==
    /\ client[c] = "AcquiringSlot"
    /\ IF (IF ReserveManyOnShutdown THEN writer.rxClosed ELSE writer.slotsClosed)
       THEN client' = [client EXCEPT ![c] = "DoneErr"]
       ELSE /\ ~ReserveManyOnShutdown /\ WriterSlotsUsed < QueueCap
            /\ client' = [client EXCEPT ![c] = "HoldingSlot"]
    /\ UNCHANGED <<queue, admitted, writer, shutdown>>

ReserveWrite(c) ==
    /\ client[c] = "HoldingSlot"
    /\ \/ /\ ~writer.rxClosed
          /\ (ReserveManyOnShutdown \/ ChannelFree > 0)
          /\ client' = [client EXCEPT ![c] = "Sending"]
       \/ /\ writer.rxClosed \/ (~ReserveManyOnShutdown /\
                                 (writer.slotsClosed \/ ChannelFree = 0))
          /\ client' = [client EXCEPT ![c] = "DoneErr"]
    /\ UNCHANGED <<queue, admitted, writer, shutdown>>

ReturnChannelSlot(nextClient) ==
    LET waiters == {c \in Clients : nextClient[c] = "AcquiringSlot"}
    IN IF ReserveManyOnShutdown /\ ~writer.rxClosed /\ waiters # {}
       THEN /\ \E c \in waiters : client' = [nextClient EXCEPT ![c] = "HoldingSlot"]
            /\ UNCHANGED shutdown
       ELSE /\ client' = nextClient
            /\ shutdown' = IF ~writer.rxClosed /\ shutdown.waiting /\
                               shutdown.reserved < ShutdownSlots
                           THEN [shutdown EXCEPT !.reserved = @ + 1]
                           ELSE shutdown

DropWrite(c) ==
    /\ client[c] \in {"AcquiringSlot", "HoldingSlot"}
    /\ LET dropped == [client EXCEPT ![c] = "Dropped"]
       IN IF ReserveManyOnShutdown /\ c \in Holding
          THEN ReturnChannelSlot(dropped)
          ELSE /\ client' = dropped /\ UNCHANGED shutdown
    /\ UNCHANGED <<queue, admitted, writer>>

PublishWrite(c) ==
    /\ c \in Sending
    /\ client' = [client EXCEPT ![c] = "Queued"]
    /\ queue' = Append(queue, c)
    /\ admitted' = admitted \cup {c}
    /\ UNCHANGED <<writer, shutdown>>

CallShutdown ==
    /\ ~shutdown.active /\ shutdown.state # "Done"
    /\ shutdown' = [shutdown EXCEPT !.active = TRUE]
    /\ UNCHANGED <<client, queue, admitted, writer>>

CancelShutdown ==
    /\ shutdown.active
    /\ (shutdown.reserved = 0 \/ shutdown.waiting)
    /\ (shutdown.state # "Joining" \/ shutdown.joinStarted)
    /\ shutdown' = [shutdown EXCEPT !.active = FALSE, !.waiting = FALSE, !.reserved = 0]
    /\ UNCHANGED <<client, queue, admitted, writer>>

CloseAdmission ==
    /\ shutdown.state = "Open"
    /\ shutdown' = [shutdown EXCEPT !.state = "Closing"]
    /\ writer' = [writer EXCEPT !.slotsClosed = TRUE]
    /\ UNCHANGED <<client, queue, admitted>>

EnterJoining == [shutdown EXCEPT !.state = "Joining", !.waiting = FALSE, !.reserved = 0]

BeginReservation ==
    /\ shutdown.state = "Closing" /\ ~shutdown.waiting /\ shutdown.reserved = 0
    /\ IF writer.rxClosed
       THEN shutdown' = EnterJoining
       ELSE LET n == IF ChannelFree < ShutdownSlots THEN ChannelFree ELSE ShutdownSlots
            IN shutdown' = [shutdown EXCEPT !.reserved = n, !.waiting = n < ShutdownSlots]
    /\ UNCHANGED <<client, queue, admitted, writer>>

ResumeReservation ==
    /\ shutdown.state = "Closing" /\ shutdown.waiting
    /\ IF writer.rxClosed
       THEN shutdown' = EnterJoining
       ELSE /\ shutdown.reserved = ShutdownSlots
            /\ shutdown' = [shutdown EXCEPT !.waiting = FALSE]
    /\ UNCHANGED <<client, queue, admitted, writer>>

SendShutdown ==
    /\ shutdown.state = "Closing" /\ ~shutdown.waiting /\ shutdown.reserved = ShutdownSlots
    /\ queue' = Append(queue, ShutdownCommand)
    /\ shutdown' = [shutdown EXCEPT !.state = "Draining", !.reserved = 0]
    /\ UNCHANGED <<client, admitted, writer>>

ObserveReply ==
    /\ shutdown.state = "Draining" /\ writer.reply \in {"Ok", "Dropped"}
    /\ shutdown' = EnterJoining
    /\ UNCHANGED <<client, queue, admitted, writer>>

StartJoin ==
    /\ shutdown.state = "Joining" /\ ~shutdown.joinStarted
    /\ shutdown' = [shutdown EXCEPT !.readerPoolClosed = TRUE, !.joinStarted = TRUE]
    /\ UNCHANGED <<client, queue, admitted, writer>>

CompleteJoin ==
    /\ shutdown.state = "Joining" /\ shutdown.joinStarted /\ writer.exited
    /\ shutdown' = [shutdown EXCEPT !.state = "Done", !.active = FALSE, !.joinStarted = FALSE]
    /\ UNCHANGED <<client, queue, admitted, writer>>

ShutdownStep ==
    /\ shutdown.active
    /\ \/ CloseAdmission \/ BeginReservation \/ ResumeReservation \/ SendShutdown
       \/ ObserveReply \/ StartJoin \/ CompleteJoin

ReceiveExec(c) ==
    /\ writer.exec = NoExec
    /\ (DrainAfterShutdown \/ writer.reply # "Saved")
    /\ \/ /\ queue # <<>> /\ Head(queue) = c
          /\ queue' = Tail(queue)
          /\ ReturnChannelSlot(client)
          /\ UNCHANGED admitted
       \/ /\ queue = <<>> /\ c \in Sending
          /\ ReturnChannelSlot([client EXCEPT ![c] = "Queued"])
          /\ admitted' = admitted \cup {c}
          /\ UNCHANGED queue
    /\ writer' = [writer EXCEPT !.exec = c]

ReceiveShutdown ==
    /\ writer.exec = NoExec /\ queue # <<>> /\ Head(queue) = ShutdownCommand
    /\ queue' = Tail(queue)
    /\ writer' = [writer EXCEPT !.rxClosed = TRUE,
                 !.reply = IF writer.panicked THEN "Dropped" ELSE "Saved"]
    /\ UNCHANGED <<client, admitted, shutdown>>

RunExec(panic) ==
    LET discard == writer.panicked /\ PanicStopsExec
    IN /\ writer.exec # NoExec
       /\ (panic => AllowWriterPanic /\ ~writer.panicked)
       /\ client' = [client EXCEPT ![writer.exec] = IF panic \/ discard THEN "DoneErr" ELSE "DoneOk"]
       /\ writer' = [writer EXCEPT !.exec = NoExec, !.panicked = @ \/ panic,
                     !.rxClosed = @ \/ panic, !.slotsClosed = @ \/ panic,
                     !.reply = IF panic /\ @ = "Saved" THEN "Dropped" ELSE @,
                     !.executedAfterPanic = @ \/ (writer.panicked /\ ~discard),
                     !.executedAfterCheckpoint = @ \/ (writer.checkpointDone /\ ~discard)]
       /\ UNCHANGED <<queue, admitted, shutdown>>

Checkpoint ==
    /\ writer.exec = NoExec /\ writer.reply = "Saved" /\ ChannelReserved = 0
    /\ IF DrainAfterShutdown
       THEN /\ queue = <<>> /\ UNCHANGED <<client, queue>>
       ELSE /\ queue' = <<>>
            /\ client' = [c \in Clients |-> IF client[c] = "Queued" THEN "DoneErr" ELSE client[c]]
    /\ writer' = [writer EXCEPT !.checkpointDone = TRUE, !.reply = "Ok"]
    /\ UNCHANGED <<admitted, shutdown>>

ExitWriter ==
    /\ writer.exec = NoExec /\ queue = <<>>
    /\ (writer.checkpointDone \/ writer.panicked)
    /\ (ChannelReserved = 0 \/ (writer.panicked /\ ~DrainAfterPanic))
    /\ writer' = [writer EXCEPT !.slotsClosed = TRUE, !.exited = TRUE]
    /\ UNCHANGED <<client, queue, admitted, shutdown>>

WriterStep ==
    /\ ~writer.exited
    /\ \/ \E c \in Clients : ReceiveExec(c)
       \/ ReceiveShutdown \/ RunExec(FALSE) \/ RunExec(TRUE) \/ Checkpoint \/ ExitWriter

ClientStep ==
    \E c \in Clients : BeginWrite(c) \/ AcquireWriterSlot(c) \/ ReserveWrite(c) \/
                      PublishWrite(c) \/ DropWrite(c)

Terminal == shutdown.state = "Done" /\ UNCHANGED vars
Next == ClientStep \/ CallShutdown \/ CancelShutdown \/ ShutdownStep \/ WriterStep \/ Terminal
Spec == Init /\ [][Next]_vars /\ WF_vars(WriterStep) /\ WF_vars(ShutdownStep)

ValidShutdownStep ==
    \/ shutdown.state' = shutdown.state
    \/ <<shutdown.state, shutdown.state'>> \in
        {<<"Open", "Closing">>, <<"Closing", "Draining">>, <<"Closing", "Joining">>,
         <<"Draining", "Joining">>, <<"Joining", "Done">>}
ValidShutdownProgress == [][ValidShutdownStep]_vars

NoQueuedWriteDroppedOnGracefulShutdown ==
    (writer.exited /\ ~writer.panicked) =>
        writer.checkpointDone /\ \A c \in admitted : client[c] = "DoneOk"
NoWriteExecutedAfterCheckpoint ==
    writer.checkpointDone => queue = <<>> /\ ~writer.executedAfterCheckpoint
NoWriteExecutedAfterWriterPanic ==
    writer.panicked => writer.slotsClosed /\ writer.rxClosed /\ ~writer.executedAfterPanic
NoCommandStrandedAtWriterExit == writer.exited => queue = <<>> /\ ChannelReserved = 0
ReaderPoolClosedBeforeDone == shutdown.state = "Done" => shutdown.readerPoolClosed /\ writer.exited
ShutdownCompletesWithoutDeadlock == shutdown.active ~> (~shutdown.active \/ shutdown.state = "Done")
====
