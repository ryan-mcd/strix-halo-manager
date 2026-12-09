package main

import (
	"context"
	"net"
	"strings"
	"testing"
	"time"

	pb "github.com/ryan-mcd/strix-halo-manager/driver/internal/driverv1"
	"google.golang.org/grpc"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/credentials/insecure"
	"google.golang.org/grpc/metadata"
	"google.golang.org/grpc/status"
	"google.golang.org/grpc/test/bufconn"
)

func TestAuthenticatedReadOnlyContract(t *testing.T) {
	const installation = "driver-fixture"
	token := strings.Repeat("a", 64)
	listener := bufconn.Listen(128 * 1024)
	server := newServer(installation, token)
	go func() { _ = server.Serve(listener) }()
	t.Cleanup(server.Stop)
	conn, err := grpc.NewClient("passthrough:///driver-fixture",
		grpc.WithTransportCredentials(insecure.NewCredentials()),
		grpc.WithContextDialer(func(ctx context.Context, _ string) (net.Conn, error) {
			return listener.DialContext(ctx)
		}))
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = conn.Close() })
	client := pb.NewPlatformDriverClient(conn)
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	request := &pb.ObserveRequest{InstallationId: installation}
	for name, header := range map[string][]string{
		"missing":   nil,
		"wrong":     {"Bearer " + strings.Repeat("b", 64)},
		"duplicate": {"Bearer " + token, "Bearer " + token},
	} {
		t.Run(name, func(t *testing.T) {
			ctx := metadata.NewOutgoingContext(ctx, metadata.MD{"authorization": header})
			if _, err := client.Observe(ctx, request); status.Code(err) != codes.Unauthenticated {
				t.Fatalf("Observe returned %v, want Unauthenticated", err)
			}
		})
	}
	auth := metadata.AppendToOutgoingContext(ctx, "authorization", "Bearer "+token)
	reply, err := client.Observe(auth, request)
	if err != nil {
		t.Fatal(err)
	}
	if reply.GetInstallationId() != installation ||
		reply.GetState() != pb.InstallationState_INSTALLATION_STATE_READY ||
		reply.GetWorkload().GetId() != "fixture-workload" ||
		reply.GetWorkload().GetProfile().GetId() != "driver-fixture-profile" ||
		reply.GetHostAvailableBytes() != uint64(13)<<30 {
		t.Fatalf("unexpected observation %v", reply)
	}
	if _, err := client.Observe(auth, &pb.ObserveRequest{InstallationId: "other"}); status.Code(err) != codes.NotFound {
		t.Fatalf("observation for another installation returned %v", err)
	}
	if _, err := client.Activate(ctx, &pb.ProfileRequest{}); status.Code(err) != codes.Unauthenticated {
		t.Fatalf("activation without credentials returned %v", err)
	}
	if _, err := client.Activate(auth, &pb.ProfileRequest{}); status.Code(err) != codes.Unimplemented {
		t.Fatalf("fixture activation returned %v, want Unimplemented", err)
	}
}
