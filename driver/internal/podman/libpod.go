package podman

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"net"
	"net/http"
	"net/netip"
	"net/url"
	"slices"
	"strconv"
	"strings"
	"time"
)

const api = "/v4.0.0/libpod"

type engine struct{ http *http.Client }

func newEngine(socket string) engine {
	dial := net.Dialer{}
	return engine{&http.Client{
		Transport: &http.Transport{
			DialContext: func(ctx context.Context, _, _ string) (net.Conn, error) {
				return dial.DialContext(ctx, "unix", socket)
			},
			IdleConnTimeout: 30 * time.Second,
		}, CheckRedirect: noRedirect,
	}}
}

func noRedirect(*http.Request, []*http.Request) error { return http.ErrUseLastResponse }

func (e engine) request(ctx context.Context, method, path string, input any, output any) (int, error) {
	limit := 5 * time.Second
	if strings.HasSuffix(path, "/stop?t=10") {
		limit = 20 * time.Second
	}
	ctx, cancel := context.WithTimeout(ctx, limit)
	defer cancel()
	return e.requestWithin(ctx, method, path, input, output)
}

func (e engine) requestWithin(ctx context.Context, method, path string, input any, output any) (int, error) {
	var body []byte
	if input != nil {
		var err error
		body, err = json.Marshal(input)
		if err != nil {
			return 0, err
		}
	}
	req, err := http.NewRequestWithContext(ctx, method, "http://podman"+path, bytes.NewReader(body))
	if err != nil {
		return 0, err
	}
	if input != nil {
		req.Header.Set("Content-Type", "application/json")
	}
	req.Close = true
	reply, err := e.http.Do(req)
	if err != nil {
		return 0, err
	}
	defer reply.Body.Close()
	data, err := readBounded(reply.Body, 4<<20)
	if err == nil && output != nil && reply.StatusCode >= 200 && reply.StatusCode < 300 {
		err = json.Unmarshal(data, output)
	}
	return reply.StatusCode, err
}

func (e engine) rootless(ctx context.Context) bool {
	var info struct {
		Host struct {
			Security struct{ Rootless bool }
		}
	}
	code, err := e.request(ctx, http.MethodGet, api+"/info", nil, &info)
	return err == nil && code == http.StatusOK && info.Host.Security.Rootless
}

type summary struct {
	ID     string `json:"Id"`
	Names  []string
	Labels map[string]string
}

func (e engine) inventory(ctx context.Context) ([]summary, error) {
	var found []summary
	code, err := e.request(ctx, http.MethodGet, api+"/containers/json?all=true", nil, &found)
	if err != nil || code != http.StatusOK || found == nil || len(found) > 1024 {
		return nil, errors.New("Libpod inventory unavailable")
	}
	for _, item := range found {
		if !digestPattern.MatchString(item.ID) {
			return nil, errors.New("invalid Libpod container ID")
		}
	}
	return found, nil
}

func candidate(items []summary, installation string) (string, bool) {
	var found string
	for _, item := range items {
		name := slices.Contains(item.Names, "strix-"+installation) || slices.Contains(item.Names, "/strix-"+installation)
		label := item.Labels[installationLabel] == installation
		if name || label {
			if !name || !label || found != "" {
				return "", false
			}
			found = item.ID
		}
	}
	return found, true
}

type inspection struct {
	ID           string `json:"Id"`
	Name         string
	ImageDigest  string
	ProcessLabel string
	State        *struct {
		Status  string
		Running *bool
	}
	Config *struct {
		Entrypoint json.RawMessage
		Cmd        []string
		Labels     map[string]string
		Env        []string
		User       string
	}
	HostConfig *struct {
		Memory         int64
		Privileged     *bool
		ReadonlyRootfs *bool
		NetworkMode    string
		SecurityOpt    []string
		CapAdd         []string
		PortBindings   map[string][]struct {
			HostIP   string `json:"HostIp"`
			HostPort string
		}
	}
	NetworkSettings struct {
		Networks map[string]struct {
			NetworkID  string
			IPAddress  netip.Addr
			MacAddress string
		}
	}
	Mounts []struct {
		Type, Source, Destination string
		RW                        *bool
	}
}

func (i *inspection) removable() bool {
	return !*i.State.Running && slices.Contains([]string{"created", "configured", "exited", "stopped"}, i.State.Status)
}

func (e engine) inspect(ctx context.Context, id string) (*inspection, error) {
	if !digestPattern.MatchString(id) {
		return nil, errors.New("invalid Libpod container ID")
	}
	var value inspection
	status, err := e.request(ctx, http.MethodGet, api+"/containers/"+id+"/json", nil, &value)
	if err == nil && status == http.StatusNotFound {
		return nil, nil
	}
	if err != nil || status != http.StatusOK {
		return nil, errors.New("Libpod inspection unavailable")
	}
	return &value, nil
}

func (i *inspection) matches(id string, s spec, private *privateNetwork) bool {
	_, digest, _ := strings.Cut(s.Image, "@")
	if i == nil || i.ID != id || strings.TrimPrefix(i.Name, "/") != s.Name || i.ImageDigest != digest ||
		i.State == nil || i.State.Running == nil || i.Config == nil || i.HostConfig == nil {
		return false
	}
	entry := make([]string, 1)
	if err := json.Unmarshal(i.Config.Entrypoint, &entry[0]); err != nil {
		if json.Unmarshal(i.Config.Entrypoint, &entry) != nil {
			return false
		}
	}
	if !slices.Equal(entry, s.Entrypoint) || !slices.Equal(i.Config.Cmd, s.Command) {
		return false
	}
	if s.User != "" && i.Config.User != s.User {
		return false
	}
	for key, value := range s.Labels {
		if i.Config.Labels[key] != value {
			return false
		}
	}
	for key, value := range s.Env {
		if !slices.Contains(i.Config.Env, key+"="+value) {
			return false
		}
	}
	h := i.HostConfig
	if h.NetworkMode != s.NetNS["nsmode"] || h.Privileged == nil || *h.Privileged ||
		h.ReadonlyRootfs == nil || !*h.ReadonlyRootfs || len(h.CapAdd) != 0 ||
		!slices.Contains(h.SecurityOpt, "no-new-privileges") || len(i.Mounts) != len(s.Mounts) {
		return false
	}
	if s.ResourceLimits != nil && h.Memory != s.ResourceLimits.Memory.Limit {
		return false
	}
	if len(s.SELinuxOptions) != 0 {
		label := strings.SplitN(i.ProcessLabel, ":", 4)
		if len(label) != 4 || s.SELinuxOptions[0] != "type:"+label[2] {
			return false
		}
	}
	for _, want := range s.Mounts {
		count := 0
		for _, actual := range i.Mounts {
			if actual.Type == "bind" && actual.Source == want.Source && actual.Destination == want.Destination &&
				actual.RW != nil && !*actual.RW {
				count++
			}
		}
		if count != 1 {
			return false
		}
	}
	if private == nil {
		binding := h.PortBindings["8080/tcp"]
		return len(h.PortBindings) == 1 && len(binding) == 1 && binding[0].HostIP == "127.0.0.1" &&
			binding[0].HostPort == strconv.Itoa(int(s.Ports[0].HostPort))
	}
	networks := i.NetworkSettings.Networks
	n, ok := networks[private.Name]
	return len(h.PortBindings) == 0 && len(networks) == 1 && ok && n.NetworkID == private.ID &&
		(!*i.State.Running || (n.IPAddress == private.IP && n.MacAddress == private.mac()))
}

func (e engine) checkNetwork(ctx context.Context, n *privateNetwork) bool {
	if n == nil {
		return true
	}
	var found struct {
		ID, Name, Driver string
		Internal         bool
		Subnets          []struct{ Subnet, Gateway string }
	}
	code, err := e.request(ctx, http.MethodGet, api+"/networks/"+n.ID+"/json", nil, &found)
	if err != nil || code != http.StatusOK || found.ID != n.ID || found.Name != n.Name ||
		found.Driver != "bridge" || !found.Internal || len(found.Subnets) == 0 || len(found.Subnets) > 16 {
		return false
	}
	matches := 0
	for _, subnet := range found.Subnets {
		network, err := netip.ParsePrefix(subnet.Subnet)
		if err != nil || network.Masked() != network {
			return false
		}
		if !network.Addr().Is4() {
			continue
		}
		gateway, err := netip.ParseAddr(subnet.Gateway)
		if err != nil || network.Bits() < 1 || network.Bits() > 30 || !network.Contains(gateway) {
			return false
		}
		mask := uint32(0xffffffff) >> network.Bits()
		last := func(ip netip.Addr) uint32 {
			v := ip.As4()
			return uint32(v[0])<<24 | uint32(v[1])<<16 | uint32(v[2])<<8 | uint32(v[3])
		}
		if tail := last(gateway) & mask; tail == 0 || tail == mask {
			return false
		}
		if network.Contains(n.IP) {
			if tail := last(n.IP) & mask; tail == 0 || tail == mask || n.IP == gateway {
				return false
			}
			matches++
		}
	}
	return matches == 1
}

func (e engine) hasImage(ctx context.Context, image string) bool {
	code, err := e.request(ctx, http.MethodGet, api+"/images/"+url.PathEscape(image)+"/exists", nil, nil)
	return err == nil && code == http.StatusNoContent
}

func (e engine) pullImage(ctx context.Context, image string) bool {
	if !imagePattern.MatchString(image) || strings.Contains(image, "://") {
		return false
	}
	query := url.Values{"reference": {image}, "policy": {"missing"}, "quiet": {"true"}, "tlsVerify": {"true"}}
	code, err := e.requestWithin(ctx, http.MethodPost, api+"/images/pull?"+query.Encode(), nil, nil)
	return err == nil && code == http.StatusOK
}

func (e engine) create(ctx context.Context, s spec) (string, error) {
	var value struct {
		ID string `json:"Id"`
	}
	code, err := e.request(ctx, http.MethodPost, api+"/containers/create", s, &value)
	if err != nil || code != http.StatusCreated || !digestPattern.MatchString(value.ID) {
		return "", errors.New("Libpod create outcome uncertain")
	}
	return value.ID, nil
}

func (e engine) start(ctx context.Context, id string) bool {
	code, err := e.request(ctx, http.MethodPost, api+"/containers/"+id+"/start", nil, nil)
	return err == nil && (code == http.StatusNoContent || code == http.StatusNotModified)
}

func (e engine) stop(ctx context.Context, id string) bool {
	code, err := e.request(ctx, http.MethodPost, api+"/containers/"+id+"/stop?t=10", nil, nil)
	return err == nil && (code == http.StatusNoContent || code == http.StatusNotModified)
}

func (e engine) remove(ctx context.Context, id string) bool {
	var removed []struct {
		ID    string  `json:"Id"`
		Error *string `json:"Err"`
	}
	code, err := e.request(ctx, http.MethodDelete, api+"/containers/"+id, nil, &removed)
	return err == nil && code == http.StatusOK && len(removed) == 1 &&
		removed[0].ID == id && removed[0].Error == nil
}
