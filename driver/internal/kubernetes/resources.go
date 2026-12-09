package kubernetes

import (
	"context"
	"errors"
	"time"

	apierrors "k8s.io/apimachinery/pkg/api/errors"
	meta "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/apis/meta/v1/unstructured"
)

func (d *Driver) template(record *resource) (*templates, error) {
	t := d.plans[record.Profile]
	if t == nil || t.profile.PlanSha256 != record.Digest {
		return nil, errChanged
	}
	return t, nil
}

func (d *Driver) inspectResource(ctx context.Context, kind resourceKind, slot *resource, template *unstructured.Unstructured) (*unstructured.Unstructured, error) {
	obj, err := d.client.get(ctx, kind, template.GetName())
	if err != nil {
		return nil, err
	}
	if slot == nil {
		if obj != nil {
			return nil, errChanged
		}
		return nil, nil
	}
	if obj == nil {
		if slot.Deleting {
			return nil, nil
		}
		// Without a recorded deletion, absence cannot distinguish a create
		// that has not yet appeared from one that was already replaced.
		return nil, errMissing
	}
	if err := d.capture(kind, slot, template, obj); err != nil {
		return nil, err
	}
	return obj, nil
}

func (d *Driver) capture(kind resourceKind, slot *resource, template, obj *unstructured.Unstructured) error {
	if !d.client.identifies(obj, kind, template.GetName()) || obj.GetResourceVersion() == "" ||
		(slot.UID != "" && string(obj.GetUID()) != slot.UID) ||
		(!slot.Deleting && obj.GetDeletionTimestamp() != nil) ||
		!matchesTemplate(obj, recordTemplate(template, slot.Nonce), d.workload.ServiceIP, slot.Deleting) {
		return errChanged
	}
	generation := obj.GetGeneration()
	if kind == deployments {
		// Foreground deletion can increment generation when Kubernetes sets
		// the deletion timestamp. The UID and approved spec must still match.
		markingDeleted := slot.Deleting && obj.GetDeletionTimestamp() != nil &&
			generation > slot.Generation && generation-slot.Generation == 1
		if generation < 1 || slot.Generation != 0 && generation != slot.Generation && !markingDeleted {
			return errChanged
		}
	}
	if slot.UID == "" {
		slot.UID = string(obj.GetUID())
		slot.Generation = generation
		return d.commit()
	}
	return nil
}

// A mutation is attempted only by the call which recorded the intent. A later
// call can establish the outcome through observation, even after restart.
func (d *Driver) create(ctx context.Context, id string, t *templates, kind resourceKind,
	slot **resource, approved *unstructured.Unstructured) (*unstructured.Unstructured, error) {
	if *slot != nil {
		return nil, errChanged
	}
	record, err := newResource(id, t)
	if err != nil {
		return nil, errJournal
	}
	*slot = record
	if err := d.commit(); err != nil {
		return nil, err
	}
	obj, err := d.client.resource(kind).Create(ctx, recordTemplate(approved, record.Nonce), meta.CreateOptions{})
	if err != nil {
		if apierrors.IsForbidden(err) || apierrors.IsUnauthorized(err) || apierrors.IsInvalid(err) || apierrors.IsBadRequest(err) {
			*slot = nil
			if err := d.commit(); err != nil {
				return nil, err
			}
			return nil, errDenied
		}
		return nil, errCreate
	}
	if err := d.capture(kind, record, approved, obj); err != nil {
		return nil, err
	}
	return obj, nil
}

func (d *Driver) deleteResource(ctx context.Context, kind resourceKind, slot **resource,
	template *unstructured.Unstructured) (bool, error) {
	record := *slot
	if record == nil {
		return true, nil
	}
	obj, err := d.inspectResource(ctx, kind, record, template)
	if err != nil {
		return false, err
	}
	if !record.Deleting {
		if kind == deployments {
			children, err := d.relatedDeploymentReplicas(ctx, record.UID)
			if err != nil {
				return false, err
			}
			record.Children = children
		}
		record.Deleting = true
		if err := d.commit(); err != nil {
			return false, err
		}
	}
	if obj != nil {
		if obj.GetDeletionTimestamp() == nil {
			uid, rv := obj.GetUID(), obj.GetResourceVersion()
			foreground := meta.DeletePropagationForeground
			err := d.client.resource(kind).Delete(ctx, template.GetName(), meta.DeleteOptions{
				Preconditions: &meta.Preconditions{UID: &uid, ResourceVersion: &rv}, PropagationPolicy: &foreground,
			})
			if err != nil && !apierrors.IsNotFound(err) {
				return false, errDelete
			}
		}
		// Observe from a separate GET on retry. A successful API response
		// does not prove that foreground removal and Pod teardown finished.
		return false, nil
	}
	if kind == deployments || kind == jobs {
		idle, err := d.dependentsAbsent(ctx, record.Children, record.UID)
		if err != nil || !idle {
			return false, err
		}
	}
	// Stop retains the Deployment identity until the runtime config retires,
	// so a restarting controller still observes a Stop to finish.
	if kind == deployments {
		return true, nil
	}
	*slot = nil
	if err := d.commit(); err != nil {
		return false, err
	}
	return true, nil
}

func (d *Driver) storage(ctx context.Context, id string, t *templates, create, requireBound bool) error {
	var obj *unstructured.Unstructured
	var err error
	if t.Claim == nil {
		obj, err = d.client.get(ctx, claims, d.workload.Storage.Claim)
		if err != nil {
			return err
		}
		if obj == nil || string(obj.GetUID()) != value(d.config.ExistingClaimUID) {
			return errStorage
		}
	} else {
		obj, err = d.inspectResource(ctx, claims, d.state.Claim, t.Claim)
		if err != nil {
			return err
		}
		if obj == nil && !create {
			if requireBound {
				return errStorage
			}
			// Read-only preflight; the first worker provisions the approved
			// claim. WaitForFirstConsumer may bind after its Job is launched.
			return nil
		}
		if obj == nil {
			obj, err = d.create(ctx, id, t, claims, &d.state.Claim, t.Claim)
			if err != nil {
				return err
			}
		}
	}
	if obj.GetDeletionTimestamp() != nil {
		return errStorage
	}
	switch field(obj.Object, "status", "phase") {
	case "Bound":
		return nil
	case "", "Pending":
		if requireBound {
			return errNotReady
		}
		return nil
	default:
		return errStorage
	}
}

func (d *Driver) service(ctx context.Context, t *templates) error {
	obj, err := d.client.get(ctx, services, d.client.name)
	if err != nil {
		return err
	}
	if obj == nil || string(obj.GetUID()) != d.config.ServiceUID || obj.GetDeletionTimestamp() != nil ||
		!matchesTemplate(obj, t.Service, d.workload.ServiceIP, false) {
		return errService
	}
	return nil
}

func (d *Driver) deployment(ctx context.Context) (*unstructured.Unstructured, *templates, error) {
	record := d.state.Deployment
	if record == nil {
		obj, err := d.client.get(ctx, deployments, d.client.name)
		if err == nil && obj != nil {
			err = errChanged
		}
		return nil, nil, err
	}
	t, err := d.template(record)
	if err != nil {
		return nil, nil, err
	}
	obj, err := d.inspectResource(ctx, deployments, record, t.Deployment)
	return obj, t, err
}

func (d *Driver) prepareRuntime(ctx context.Context, id string, target *templates) error {
	record := d.state.Runtime
	if record != nil {
		t, err := d.template(record)
		if err != nil {
			return err
		}
		if t.RuntimeConfig == nil {
			return errChanged
		}
		if record.Deleting || record.Digest != target.profile.PlanSha256 {
			done, err := d.deleteResource(ctx, configMaps, &d.state.Runtime, t.RuntimeConfig)
			if err != nil {
				return err
			}
			if !done {
				return errNotReady
			}
		} else {
			_, err := d.inspectResource(ctx, configMaps, record, t.RuntimeConfig)
			return err
		}
	}
	obj, err := d.client.get(ctx, configMaps, d.client.name+"-runtime")
	if err != nil {
		return err
	}
	if obj != nil {
		return errChanged
	}
	if target.RuntimeConfig != nil {
		_, err = d.create(ctx, id, target, configMaps, &d.state.Runtime, target.RuntimeConfig)
	}
	return err
}

func (d *Driver) verifyRuntime(ctx context.Context, t *templates) error {
	if t.RuntimeConfig == nil {
		if d.state.Runtime != nil {
			return errChanged
		}
		obj, err := d.client.get(ctx, configMaps, d.client.name+"-runtime")
		if err == nil && obj != nil {
			return errChanged
		}
		return err
	}
	record := d.state.Runtime
	if record == nil || record.Deleting || record.Digest != t.profile.PlanSha256 {
		return errChanged
	}
	_, err := d.inspectResource(ctx, configMaps, record, t.RuntimeConfig)
	return err
}

func (d *Driver) readyBackend(ctx context.Context, obj *unstructured.Unstructured, t *templates) (string, error) {
	if obj == nil || obj.GetDeletionTimestamp() != nil || count(obj.Object, "status", "observedGeneration") != obj.GetGeneration() {
		return "", errNotReady
	}
	for _, name := range []string{"replicas", "updatedReplicas", "readyReplicas", "availableReplicas"} {
		if count(obj.Object, "status", name) != 1 {
			return "", errNotReady
		}
	}
	if err := d.service(ctx, t); err != nil {
		return "", err
	}
	if err := d.storage(ctx, "", t, false, true); err != nil {
		return "", err
	}
	if err := d.verifyRuntime(ctx, t); err != nil {
		return "", err
	}
	return d.backend(ctx, string(obj.GetUID()))
}

func (d *Driver) verifyBackend(ctx context.Context, t *templates, podUID string) error {
	obj, _, err := d.deployment(ctx)
	if err != nil {
		return err
	}
	id, err := d.readyBackend(ctx, obj, t)
	if err == nil && id != podUID {
		return errChanged
	}
	return err
}

var (
	errNotReady   = errors.New("kubernetes_not_ready")
	errChanged    = errors.New("kubernetes_ownership_changed")
	errIncomplete = errors.New("kubernetes_inventory_incomplete")
	errMissing    = errors.New("kubernetes_recorded_object_missing")
	errStorage    = errors.New("kubernetes_storage_unavailable")
	errService    = errors.New("kubernetes_service_changed")
	errJournal    = errors.New("kubernetes_journal_unavailable")
	errDenied     = errors.New("kubernetes_write_rejected")
	errCreate     = errors.New("kubernetes_create_outcome_uncertain")
	errDelete     = errors.New("kubernetes_delete_outcome_uncertain")
	errBusy       = errors.New("kubernetes_workload_exists")
)

const pollBudget = 40 * time.Second
