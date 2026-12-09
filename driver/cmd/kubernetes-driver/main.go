// Command kubernetes-driver serves the v1 contract for one approved installation.
package main

import (
	"flag"
	"fmt"
	"log"

	"github.com/ryan-mcd/strix-halo-manager/driver/internal/drivertransport"
	pb "github.com/ryan-mcd/strix-halo-manager/driver/internal/driverv1"
	"github.com/ryan-mcd/strix-halo-manager/driver/internal/kubernetes"
)

func run() error {
	address := flag.String("listen", "127.0.0.1:8092", "literal IP and port")
	private := flag.Bool("allow-private-listener", false, "allow binding the driver's private Pod IP")
	config := flag.String("config", "", "administrator-owned Kubernetes configuration")
	renderer := flag.String("templates", "/strix-kube-templates", "absolute path to the local template renderer")
	cert := flag.String("tls-cert", "", "server certificate PEM")
	key := flag.String("tls-key", "", "server private key PEM")
	tokenFile := flag.String("token-file", "", "controller-to-driver bearer credential file")
	flag.Parse()

	token, err := drivertransport.TokenFromFile(*tokenFile)
	if err != nil {
		return err
	}
	driver, err := kubernetes.Open(*config, *renderer, token)
	if err != nil {
		return err
	}
	defer driver.Close()
	listen := drivertransport.ListenTLS
	if *private {
		listen = drivertransport.ListenPrivateTLS
	}
	listener, option, err := listen(*address, *cert, *key)
	if err != nil {
		return err
	}
	defer listener.Close()
	server := drivertransport.NewServer(token, option)
	pb.RegisterPlatformDriverServer(server, driver)
	fmt.Println(listener.Addr())
	return server.Serve(listener)
}

func main() {
	if err := run(); err != nil {
		log.Fatal(err)
	}
}
