// Package drivertransport configures the authenticated driver boundary.
package drivertransport

import (
	"context"
	"crypto/subtle"
	"crypto/tls"
	"encoding/hex"
	"fmt"
	"io"
	"net"
	"os"
	"strings"
	"sync"
	"time"

	"google.golang.org/grpc"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/credentials"
	"google.golang.org/grpc/metadata"
	"google.golang.org/grpc/status"
)

func NewServer(token string, options ...grpc.ServerOption) *grpc.Server {
	expected := []byte("Bearer " + token)
	authenticate := func(ctx context.Context, req any, _ *grpc.UnaryServerInfo, next grpc.UnaryHandler) (any, error) {
		auth := metadata.ValueFromIncomingContext(ctx, "authorization")
		if len(auth) != 1 || subtle.ConstantTimeCompare([]byte(auth[0]), expected) != 1 {
			return nil, status.Error(codes.Unauthenticated, "driver credential required")
		}
		return next(ctx, req)
	}
	options = append(options, grpc.UnaryInterceptor(authenticate),
		grpc.MaxRecvMsgSize(64*1024), grpc.MaxSendMsgSize(4*1024*1024), grpc.WaitForHandlers(true))
	return grpc.NewServer(options...)
}

func TokenFromFile(path string) (string, error) {
	file, err := os.Open(path)
	if err != nil {
		return "", err
	}
	defer file.Close()
	data, err := io.ReadAll(io.LimitReader(file, 129))
	if err != nil {
		return "", err
	}
	token := strings.TrimSpace(string(data))
	if len(data) > 128 || len(token) != 64 || strings.ToLower(token) != token {
		return "", fmt.Errorf("expected a 32-byte lowercase hex driver credential")
	}
	if _, err := hex.DecodeString(token); err != nil {
		return "", fmt.Errorf("expected a 32-byte lowercase hex driver credential")
	}
	return token, nil
}

// ListenTLS binds only a literal loopback address on the current deployment.
func ListenTLS(address, cert, key string) (net.Listener, grpc.ServerOption, error) {
	return listenTLS(address, cert, key, false)
}

// ListenPrivateTLS permits an explicit private IP for a driver in a separate Pod.
func ListenPrivateTLS(address, cert, key string) (net.Listener, grpc.ServerOption, error) {
	return listenTLS(address, cert, key, true)
}

// ListenMesh accepts plaintext HTTP/2 behind an authenticated mesh proxy.
func ListenMesh(address string) (net.Listener, error) {
	if err := validateAddress(address, true); err != nil {
		return nil, err
	}
	return net.Listen("tcp", address)
}

func validateAddress(address string, private bool) error {
	host, _, err := net.SplitHostPort(address)
	ip := net.ParseIP(host)
	if err != nil || !(ip.IsLoopback() || private && ip.IsPrivate()) {
		return fmt.Errorf("driver listen address must be a literal IP on the allowed network and a port")
	}
	return nil
}

func listenTLS(address, cert, key string, private bool) (net.Listener, grpc.ServerOption, error) {
	if err := validateAddress(address, private); err != nil {
		return nil, nil, err
	}
	certificate, err := tls.LoadX509KeyPair(cert, key)
	if err != nil {
		return nil, nil, err
	}
	listener, err := net.Listen("tcp", address)
	if err != nil {
		return nil, nil, err
	}
	current := &certificate
	var mu sync.Mutex
	var nextCheck time.Time
	return listener, grpc.Creds(credentials.NewTLS(&tls.Config{
		MinVersion: tls.VersionTLS12,
		GetCertificate: func(*tls.ClientHelloInfo) (*tls.Certificate, error) {
			mu.Lock()
			defer mu.Unlock()
			if now := time.Now(); !now.Before(nextCheck) {
				nextCheck = now.Add(5 * time.Second)
				// Keep the most recent valid pair if one Secret projection is incomplete.
				if pair, err := tls.LoadX509KeyPair(cert, key); err == nil {
					current = &pair
				}
			}
			return current, nil
		},
	})), nil
}
