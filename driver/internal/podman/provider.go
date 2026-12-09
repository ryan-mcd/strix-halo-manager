package podman

import (
	"context"
	"errors"
	"net/http"

	"github.com/ryan-mcd/strix-halo-manager/driver/internal/provider"
)

func (d *Driver) providerGet(ctx context.Context, path string, limit int64) ([]byte, error) {
	token, err := servingToken(d.config.ServingCredential)
	if err != nil || token == d.driverToken {
		return nil, errors.New("provider credential unavailable")
	}
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, "http://"+d.config.Provider.String()+path, nil)
	if err != nil {
		return nil, err
	}
	req.Header.Set("Authorization", "Bearer "+token)
	reply, err := d.provider.Do(req)
	if err != nil {
		return nil, err
	}
	defer reply.Body.Close()
	if reply.StatusCode != http.StatusOK {
		return nil, errors.New("provider unavailable")
	}
	return readBounded(reply.Body, limit)
}

func (d *Driver) probe(ctx context.Context, p *plan) string {
	return provider.Probe(ctx, d.providerGet, p.Runtime.Adapter, p.Profile.Alias)
}

func (d *Driver) providerMetrics(ctx context.Context, adapter string) [4]*uint64 {
	return provider.Metrics(ctx, d.providerGet, adapter)
}
