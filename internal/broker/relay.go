package broker

import (
	"io"
	"net"
	"sync"
	"time"

	"github.com/DiamondGo/HttpBroker/internal/tunnelproto"
	"github.com/DiamondGo/pollmux"
	"go.uber.org/zap"
)

// providerDetachedNotice is how long a resumable provider must have had no
// transport attached before a new stream towards it is logged at Info as
// stalled. A healthy pure-batch provider has nothing attached for a round
// trip after every poll, plus its poll_interval after an idle one, so this
// must stay well above that gap; a provider whose poll_interval approaches
// it can still trip the Info line after idle polls.
const providerDetachedNotice = 5 * time.Second

// Relay manages yamux sessions and bridges streams between consumers and providers.
type Relay struct {
	registry *EndpointRegistry
	logger   *zap.Logger
	// resumeGrace is the effective grace pollmux gives every resumable
	// session, so a resume deadline can be turned back into time detached.
	resumeGrace time.Duration
}

// NewRelay creates a new Relay with the given registry and logger.
// resumeGrace must be the effective ServerConfig.ResumeGrace, default applied.
func NewRelay(registry *EndpointRegistry, logger *zap.Logger, resumeGrace time.Duration) *Relay {
	return &Relay{
		registry:    registry,
		logger:      logger,
		resumeGrace: resumeGrace,
	}
}

// providerDetachedLong reports whether a provider whose resume grace ends at
// deadline has been detached for at least providerDetachedNotice by now.
func (r *Relay) providerDetachedLong(deadline, now time.Time) bool {
	return r.resumeGrace-deadline.Sub(now) >= providerDetachedNotice
}

// HandleProvider sets up yamux on the provider session and registers it.
// Blocks until the provider disconnects, then closes all consumer yamux sessions
// for this endpoint so consumers detect the failure immediately.
func (r *Relay) HandleProvider(session *brokerSession) {
	consumerCount := r.registry.ConsumerCount(session.Endpoint)
	r.logger.Info("provider connected",
		zap.String("session_id", session.ID),
		zap.String("endpoint", session.Endpoint),
		zap.Int("active_consumers", consumerCount),
	)

	// Provider connection: broker is yamux client (opens streams TO provider).
	yamuxSess, err := pollmux.ClientSession(session)
	if err != nil {
		r.logger.Error("failed to create yamux client session for provider",
			zap.String("session_id", session.ID),
			zap.Error(err),
		)
		return
	}
	// Only a provider that actually got registered may remove the endpoint's
	// provider on exit. Without this, a duplicate provider (SetProvider
	// rejected because one is already active) would still run RemoveProvider
	// in its deferred cleanup, evicting the *active* provider's registration
	// and tearing down every consumer tunnel on the endpoint.
	registered := false
	defer func() {
		yamuxSess.Close()
		if !registered {
			return
		}
		// RemoveProvider closes all consumer yamux sessions for this endpoint,
		// causing each consumer to detect the disconnection and re-register.
		// It also unblocks any bridgeStream goroutines waiting in WaitForProvider.
		r.registry.RemoveProvider(session.Endpoint, session.ID)
		r.logger.Info("provider disconnected — notified all consumers to reconnect",
			zap.String("session_id", session.ID),
			zap.String("endpoint", session.Endpoint),
		)
	}()

	// Register the provider with its yamux session.
	replaced, mismatched, err := r.registry.SetProvider(session.Endpoint, session, yamuxSess)
	if err != nil {
		r.logger.Error("failed to register provider",
			zap.String("session_id", session.ID),
			zap.String("endpoint", session.Endpoint),
			zap.Error(err),
		)
		return
	}
	registered = true
	if replaced != nil {
		// Its HandleProvider then finds itself no longer registered and
		// leaves the consumers alone (RemoveProvider checks the session).
		replaced.Close()
		r.logger.Info("provider reconnected; replaced its previous session",
			zap.String("session_id", session.ID),
			zap.String("replaced_session_id", replaced.ID),
			zap.String("endpoint", session.Endpoint),
		)
	}
	warnIfHalfResumable(r.logger, session, mismatched)

	// Notify any bridgeStream goroutines waiting for a provider to arrive.
	r.registry.NotifyProviderArrived(session.Endpoint)

	// Block until the yamux session closes (provider disconnects).
	<-yamuxSess.CloseChan()
}

// HandleConsumer sets up yamux on the consumer session and starts accepting streams.
// Blocks until the consumer disconnects.
func (r *Relay) HandleConsumer(session *brokerSession) {
	hasProvider := r.registry.HasProvider(session.Endpoint)
	r.logger.Info("consumer connected",
		zap.String("session_id", session.ID),
		zap.String("endpoint", session.Endpoint),
		zap.Bool("provider_available", hasProvider),
	)
	if !hasProvider {
		r.logger.Warn(
			"consumer connected but no provider is available yet — streams will wait indefinitely for provider",
			zap.String("endpoint", session.Endpoint),
		)
	}

	// Consumer connection: broker is yamux server (accepts streams FROM consumer).
	r.logger.Debug("creating yamux server session for consumer")
	yamuxSess, err := pollmux.ServerSession(session)
	if err != nil {
		r.logger.Error("failed to create yamux server session for consumer",
			zap.String("session_id", session.ID),
			zap.Error(err),
		)
		return
	}

	// Register the consumer yamux session so it can be closed when the provider
	// disconnects, allowing the consumer to detect the failure immediately.
	r.registry.RegisterConsumerYamux(session.Endpoint, session.ID, yamuxSess)

	defer func() {
		yamuxSess.Close()
		r.registry.UnregisterConsumerYamux(session.Endpoint, session.ID)
		r.logger.Info("consumer disconnected",
			zap.String("session_id", session.ID),
			zap.String("endpoint", session.Endpoint),
		)
	}()

	// sessionDone is closed when this consumer's yamux session ends.
	// Passed to bridgeStream so WaitForProvider can abort if the consumer leaves.
	sessionDone := yamuxSess.CloseChan()

	// Accept streams from the consumer and bridge them to the provider.
	for {
		r.logger.Debug("waiting for consumer stream (yamux accept)")
		stream, err := yamuxSess.Accept()
		if err != nil {
			if err != io.EOF {
				r.logger.Debug("consumer yamux accept error",
					zap.String("session_id", session.ID),
					zap.Error(err),
				)
			}
			return
		}

		r.logger.Debug("consumer stream accepted, bridging to provider")
		go r.bridgeStream(stream, session.Endpoint, sessionDone)
	}
}

// bridgeStream handles a single consumer yamux stream:
//  1. Read the target header (tunnelproto.ReadTarget)
//  2. Wait for a provider yamux session — indefinitely, but cancels if the
//     consumer yamux session closes (sessionDone fires). This handles the
//     "consumer connects before provider" case: the browser request is held
//     until the provider arrives, rather than failing immediately.
//  3. Open a new yamux stream to the provider
//  4. Write target address to the provider stream
//  5. Bridge with bidirectional io.Copy
func (r *Relay) bridgeStream(
	consumerStream net.Conn,
	endpointName string,
	sessionDone <-chan struct{},
) {
	defer consumerStream.Close()

	// Step 1: Read target address from consumer stream.
	targetAddr, err := tunnelproto.ReadTarget(consumerStream)
	if err != nil {
		r.logger.Error("failed to read target from consumer stream",
			zap.String("endpoint", endpointName),
			zap.Error(err),
		)
		return
	}

	r.logger.Debug("bridging stream",
		zap.String("endpoint", endpointName),
		zap.String("target", targetAddr),
	)

	// Step 2: Wait for a provider yamux session.
	// WaitForProvider blocks until a provider registers or sessionDone fires.
	// If the consumer disconnects (or the broker closes the consumer's yamux
	// session because the provider left), sessionDone fires and we abort.
	providerYamux, ok := r.registry.WaitForProvider(endpointName, sessionDone)
	if !ok {
		r.logger.Debug("consumer session ended while waiting for provider — stream dropped",
			zap.String("endpoint", endpointName),
			zap.String("target", targetAddr),
		)
		return
	}

	// Step 3: Open a new yamux stream to the provider.
	//
	// If the provider negotiated a resumable session and its transport is
	// currently down, Open still returns at once — the SYN lands in the
	// session's outbound buffer, which pollmux does not bound — but nothing
	// moves on the stream until the provider resumes. Should the resume
	// grace expire first, pollmux retires the session, the yamux session
	// closes, and this stream errors out like any other provider loss. That
	// is deliberate (a blip must not fail requests outright), but it means a
	// new request can wait up to ResumeGrace, so leave a trace of it.
	if deadline, detached := r.registry.ProviderResumeDeadline(endpointName); detached {
		fields := []zap.Field{
			zap.String("endpoint", endpointName),
			zap.String("target", targetAddr),
			zap.Duration("resume_grace_left", time.Until(deadline)),
		}
		if r.providerDetachedLong(deadline, time.Now()) {
			r.logger.Info("provider transport is detached; stream will stall until it resumes", fields...)
		} else {
			r.logger.Debug("provider has no transport attached; stream waits for its next poll or resume", fields...)
		}
	}
	providerStream, err := providerYamux.Open()
	if err != nil {
		r.logger.Error("failed to open stream to provider",
			zap.String("endpoint", endpointName),
			zap.String("target", targetAddr),
			zap.Error(err),
		)
		return
	}
	defer providerStream.Close()

	// Step 4: Write target address to the provider stream.
	if err := tunnelproto.WriteTarget(providerStream, targetAddr); err != nil {
		r.logger.Error("failed to write address to provider stream",
			zap.String("endpoint", endpointName),
			zap.String("target", targetAddr),
			zap.Error(err),
		)
		return
	}

	// Step 5: Bridge with bidirectional io.Copy.
	errConsumerToProvider, errProviderToConsumer := bridgeConns(providerStream, consumerStream)
	for _, err := range [...]error{errConsumerToProvider, errProviderToConsumer} {
		if err != nil && err != io.EOF {
			r.logger.Debug("bridge stream copy error",
				zap.String("endpoint", endpointName),
				zap.String("target", targetAddr),
				zap.Error(err),
			)
		}
	}

	r.logger.Debug("bridge stream completed",
		zap.String("endpoint", endpointName),
		zap.String("target", targetAddr),
	)
}

// bridgeConns copies data bidirectionally between a and b until both
// directions finish, then reports each direction's io.Copy error.
//
// Each goroutine closes only the connection it writes to, once its own
// copy completes — never the connection owned by the other goroutine.
// Closing the other connection would race its still-in-progress Write
// calls (e.g. when one side has half-closed its write direction but is
// still receiving a large/streamed response from the other), truncating
// data that was never actually finished relaying.
func bridgeConns(a, b net.Conn) (errBtoA error, errAtoB error) {
	var wg sync.WaitGroup
	wg.Add(2)

	go func() {
		defer wg.Done()
		_, err := io.Copy(a, b)
		a.Close()
		errBtoA = err
	}()

	go func() {
		defer wg.Done()
		_, err := io.Copy(b, a)
		b.Close()
		errAtoB = err
	}()

	wg.Wait()
	return errBtoA, errAtoB
}
