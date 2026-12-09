package kubernetes

import (
	"context"
	"errors"
	"io"
	"net/http"
	"net/url"
	"strings"
	"time"

	apierrors "k8s.io/apimachinery/pkg/api/errors"
	meta "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/apis/meta/v1/unstructured"
	"k8s.io/apimachinery/pkg/runtime/schema"
	"k8s.io/client-go/dynamic"
	"k8s.io/client-go/rest"
)

type resourceKind struct {
	resource  schema.GroupVersionResource
	api, kind string
}

var (
	deployments    = resourceKind{schema.GroupVersionResource{Group: "apps", Version: "v1", Resource: "deployments"}, "apps/v1", "Deployment"}
	replicasets    = resourceKind{schema.GroupVersionResource{Group: "apps", Version: "v1", Resource: "replicasets"}, "apps/v1", "ReplicaSet"}
	jobs           = resourceKind{schema.GroupVersionResource{Group: "batch", Version: "v1", Resource: "jobs"}, "batch/v1", "Job"}
	claims         = resourceKind{schema.GroupVersionResource{Version: "v1", Resource: "persistentvolumeclaims"}, "v1", "PersistentVolumeClaim"}
	services       = resourceKind{schema.GroupVersionResource{Version: "v1", Resource: "services"}, "v1", "Service"}
	configMaps     = resourceKind{schema.GroupVersionResource{Version: "v1", Resource: "configmaps"}, "v1", "ConfigMap"}
	pods           = resourceKind{schema.GroupVersionResource{Version: "v1", Resource: "pods"}, "v1", "Pod"}
	endpointSlices = resourceKind{schema.GroupVersionResource{Group: "discovery.k8s.io", Version: "v1", Resource: "endpointslices"}, "discovery.k8s.io/v1", "EndpointSlice"}
)

type client struct {
	api  dynamic.Interface
	ns   string
	name string
}

type kubeTransport struct {
	upstream           http.RoundTripper
	token              string
	forbidden          string
	providerCredential string
}

func (t kubeTransport) RoundTrip(req *http.Request) (*http.Response, error) {
	token, err := readToken(t.token)
	providerToken, providerErr := readToken(t.providerCredential)
	if err != nil || providerErr != nil || token == t.forbidden || token == providerToken ||
		strings.ContainsFunc(token, func(c rune) bool {
			return !(c >= 'A' && c <= 'Z' || c >= 'a' && c <= 'z' || c >= '0' && c <= '9' || strings.ContainsRune("._-", c))
		}) {
		return nil, errors.New("unavailable Kubernetes API credential")
	}
	copy := req.Clone(req.Context())
	copy.Header.Set("Authorization", "Bearer "+token)
	resp, err := t.upstream.RoundTrip(copy)
	if err != nil {
		return nil, err
	}
	resp.Body = &boundedBody{ReadCloser: resp.Body, remaining: 16 << 20}
	return resp, nil
}

type boundedBody struct {
	io.ReadCloser
	remaining int64
}

func (b *boundedBody) Read(p []byte) (int, error) {
	if b.remaining == 0 {
		var extra [1]byte
		n, err := b.ReadCloser.Read(extra[:])
		if n != 0 {
			return 0, errors.New("Kubernetes response exceeds size limit")
		}
		return 0, err
	}
	if int64(len(p)) > b.remaining {
		p = p[:b.remaining]
	}
	n, err := b.ReadCloser.Read(p)
	b.remaining -= int64(n)
	return n, err
}

func noRedirect(*http.Request, []*http.Request) error { return http.ErrUseLastResponse }

func makeClient(c config, w workloadConfig, driverToken, providerCredential string) (client, error) {
	ca, err := readFile(c.CAPath, maxConfig)
	if err != nil || len(ca) == 0 {
		return client{}, errors.New("unavailable Kubernetes API CA")
	}
	settings := &rest.Config{
		Host: c.origin(), TLSClientConfig: rest.TLSClientConfig{CAData: ca},
		Proxy:   func(*http.Request) (*url.URL, error) { return nil, nil },
		Timeout: 10 * time.Second, QPS: 35, Burst: 50,
		WrapTransport: func(upstream http.RoundTripper) http.RoundTripper {
			return kubeTransport{upstream, c.TokenPath, driverToken, providerCredential}
		},
	}
	transport, err := rest.HTTPClientFor(settings)
	if err != nil {
		return client{}, err
	}
	transport.CheckRedirect = noRedirect
	kube, err := dynamic.NewForConfigAndClient(settings, transport)
	return client{api: kube, ns: w.Namespace, name: "strix-" + w.Installation}, err
}

func (c client) resource(k resourceKind) dynamic.ResourceInterface {
	return c.api.Resource(k.resource).Namespace(c.ns)
}

func (c client) get(ctx context.Context, k resourceKind, name string) (*unstructured.Unstructured, error) {
	obj, err := c.resource(k).Get(ctx, name, meta.GetOptions{})
	if apierrors.IsNotFound(err) {
		return nil, nil
	}
	if err != nil {
		return nil, err
	}
	if !c.identifies(obj, k, name) {
		return nil, errChanged
	}
	return obj, nil
}

func (c client) list(ctx context.Context, k resourceKind, label string) ([]unstructured.Unstructured, error) {
	list, err := c.resource(k).List(ctx, meta.ListOptions{LabelSelector: label, Limit: 4096})
	if err != nil {
		return nil, err
	}
	if list.GetContinue() != "" || len(list.Items) > 4096 {
		return nil, errIncomplete
	}
	for i := range list.Items {
		item := &list.Items[i]
		if !c.identifies(item, k, item.GetName()) {
			return nil, errChanged
		}
	}
	return list.Items, nil
}

func (c client) identifies(obj *unstructured.Unstructured, k resourceKind, name string) bool {
	return obj != nil && obj.GetAPIVersion() == k.api && obj.GetKind() == k.kind && obj.GetNamespace() == c.ns &&
		obj.GetName() == name && dnsName(name) && uidFormat.MatchString(string(obj.GetUID()))
}
