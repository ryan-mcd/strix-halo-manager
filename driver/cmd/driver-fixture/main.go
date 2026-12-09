// Command driver-fixture serves one synthetic installation over the driver protocol.
package main

import (
	"context"
	"flag"
	"fmt"
	"log"
	"strings"

	"github.com/ryan-mcd/strix-halo-manager/driver/internal/drivertransport"
	pb "github.com/ryan-mcd/strix-halo-manager/driver/internal/driverv1"
	"google.golang.org/grpc"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"
)

type fixture struct {
	pb.UnimplementedPlatformDriverServer
	installation string
}

func (f *fixture) Observe(_ context.Context, request *pb.ObserveRequest) (*pb.Observation, error) {
	if request.GetInstallationId() != f.installation {
		return nil, status.Error(codes.NotFound, "unknown installation")
	}
	capacity, available := uint64(16)<<30, uint64(13)<<30
	return &pb.Observation{
		InstallationId:     f.installation,
		State:              pb.InstallationState_INSTALLATION_STATE_READY,
		HostCapacityBytes:  &capacity,
		HostAvailableBytes: &available,
		Workload: &pb.WorkloadIdentity{
			Id: "fixture-workload",
			Profile: &pb.ProfileRef{
				Id:         "driver-fixture-profile",
				PlanSha256: strings.Repeat("a", 64),
			},
			ActivationOperationId: "fixture-activation",
		},
	}, nil
}

func newServer(installation, token string, options ...grpc.ServerOption) *grpc.Server {
	server := drivertransport.NewServer(token, options...)
	pb.RegisterPlatformDriverServer(server, &fixture{installation: installation})
	return server
}

func run() error {
	listen := flag.String("listen", "127.0.0.1:0", "loopback IP and port")
	installation := flag.String("installation", "driver-fixture", "installation ID")
	cert := flag.String("tls-cert", "", "server certificate PEM")
	key := flag.String("tls-key", "", "server private key PEM")
	tokenPath := flag.String("token-file", "", "bearer credential file")
	flag.Parse()

	if *installation == "" {
		return fmt.Errorf("installation ID is required")
	}
	token, err := drivertransport.TokenFromFile(*tokenPath)
	if err != nil {
		return err
	}
	listener, tlsOption, err := drivertransport.ListenTLS(*listen, *cert, *key)
	if err != nil {
		return err
	}
	defer listener.Close()
	server := newServer(*installation, token, tlsOption)
	fmt.Println(listener.Addr())
	return server.Serve(listener)
}

func main() {
	if err := run(); err != nil {
		log.Fatal(err)
	}
}
