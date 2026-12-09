// Command podman-driver serves an administrator-approved rootless installation.
package main

import (
	"flag"
	"fmt"
	"log"

	"github.com/ryan-mcd/strix-halo-manager/driver/internal/drivertransport"
	pb "github.com/ryan-mcd/strix-halo-manager/driver/internal/driverv1"
	"github.com/ryan-mcd/strix-halo-manager/driver/internal/podman"
)

func run() error {
	address := flag.String("listen", "127.0.0.1:8092", "loopback IP and port")
	config := flag.String("config", "", "administrator-owned Podman backend configuration")
	cert := flag.String("tls-cert", "", "server certificate PEM")
	key := flag.String("tls-key", "", "server private key PEM")
	tokenFile := flag.String("token-file", "", "controller-to-driver bearer credential file")
	flag.Parse()

	token, err := drivertransport.TokenFromFile(*tokenFile)
	if err != nil {
		return err
	}
	driver, err := podman.Open(*config, token)
	if err != nil {
		return err
	}
	defer driver.Close()
	listener, tlsOption, err := drivertransport.ListenTLS(*address, *cert, *key)
	if err != nil {
		return err
	}
	defer listener.Close()
	server := drivertransport.NewServer(token, tlsOption)
	pb.RegisterPlatformDriverServer(server, driver)
	fmt.Println(listener.Addr())
	return server.Serve(listener)
}

func main() {
	if err := run(); err != nil {
		log.Fatal(err)
	}
}
