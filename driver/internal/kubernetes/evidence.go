package kubernetes

import (
	"context"
	"net/netip"
	"slices"

	"k8s.io/apimachinery/pkg/apis/meta/v1/unstructured"
)

const instanceLabel = "app.kubernetes.io/instance"

func field(obj map[string]any, path ...string) string {
	str, _, _ := unstructured.NestedString(obj, path...)
	return str
}

func count(obj map[string]any, path ...string) int64 {
	val, _, err := unstructured.NestedInt64(obj, path...)
	if err != nil {
		return -1
	}
	return val
}

func boolean(obj map[string]any, path ...string) bool {
	val, _, _ := unstructured.NestedBool(obj, path...)
	return val
}

func array(obj map[string]any, path ...string) []any {
	items, _, _ := unstructured.NestedSlice(obj, path...)
	return items
}

func object(value any) map[string]any {
	obj, _ := value.(map[string]any)
	return obj
}

func owner(obj *unstructured.Unstructured, k resourceKind) (string, string, bool) {
	var name, uid string
	for _, ref := range obj.GetOwnerReferences() {
		if ref.Controller == nil || !*ref.Controller {
			continue
		}
		if uid != "" || ref.Kind != k.kind || ref.APIVersion != k.api ||
			!dnsName(ref.Name) || !uidFormat.MatchString(string(ref.UID)) {
			return "", "", false
		}
		name, uid = ref.Name, string(ref.UID)
	}
	return name, uid, uid != ""
}

func references(obj *unstructured.Unstructured, uids ...string) bool {
	for _, ref := range obj.GetOwnerReferences() {
		if slices.Contains(uids, string(ref.UID)) {
			return true
		}
	}
	return false
}

func (d *Driver) backend(ctx context.Context, deploymentUID string) (string, error) {
	items, err := d.client.list(ctx, endpointSlices, "kubernetes.io/service-name="+d.client.name)
	if err != nil {
		return "", err
	}
	if len(items) == 0 {
		return "", errNotReady
	}
	if len(items) > 2 {
		return "", errChanged
	}
	var podName, podUID string
	families := map[string]bool{}
	addresses := map[netip.Addr]bool{}
	for i := range items {
		item := &items[i]
		name, uid, valid := owner(item, services)
		if !valid || name != d.client.name || uid != d.config.ServiceUID || item.GetDeletionTimestamp() != nil ||
			item.GetLabels()["kubernetes.io/service-name"] != d.client.name {
			return "", errChanged
		}
		ports := array(item.Object, "ports")
		if len(ports) != 1 || field(object(ports[0]), "name") != "inference" ||
			field(object(ports[0]), "protocol") != "TCP" || count(object(ports[0]), "port") != 8080 {
			return "", errChanged
		}
		targets := array(item.Object, "endpoints")
		if len(targets) == 0 {
			return "", errNotReady
		}
		if len(targets) != 1 {
			return "", errChanged
		}
		target := object(targets[0])
		name = field(target, "targetRef", "name")
		uid = field(target, "targetRef", "uid")
		if field(target, "targetRef", "kind") != "Pod" || field(target, "targetRef", "namespace") != d.client.ns ||
			!dnsName(name) || !uidFormat.MatchString(uid) || (podUID != "" && (podUID != uid || podName != name)) {
			return "", errChanged
		}
		if boolean(target, "conditions", "terminating") || !boolean(target, "conditions", "ready") {
			return "", errNotReady
		}
		podName, podUID = name, uid
		family := field(item.Object, "addressType")
		targetAddresses := array(target, "addresses")
		if families[family] || (family != "IPv4" && family != "IPv6") || len(targetAddresses) < 1 || len(targetAddresses) > 2 {
			return "", errChanged
		}
		families[family] = true
		for _, value := range targetAddresses {
			text, _ := value.(string)
			ip, err := netip.ParseAddr(text)
			if err != nil || ip.Zone() != "" || ip.Is4In6() || (family == "IPv4") != ip.Is4() || addresses[ip] {
				return "", errChanged
			}
			addresses[ip] = true
		}
	}
	pod, err := d.client.get(ctx, pods, podName)
	if err != nil {
		return "", err
	}
	if pod == nil || string(pod.GetUID()) != podUID || pod.GetDeletionTimestamp() != nil ||
		field(pod.Object, "status", "phase") != "Running" || !podAddresses(pod, addresses) {
		return "", errChanged
	}
	rsName, rsUID, valid := owner(pod, replicasets)
	if !valid {
		return "", errChanged
	}
	rs, err := d.client.get(ctx, replicasets, rsName)
	if err != nil {
		return "", err
	}
	if rs == nil || string(rs.GetUID()) != rsUID || rs.GetDeletionTimestamp() != nil {
		return "", errChanged
	}
	name, uid, valid := owner(rs, deployments)
	if !valid || name != d.client.name || uid != deploymentUID {
		return "", errChanged
	}
	return podUID, nil
}

func podAddresses(pod *unstructured.Unstructured, expected map[netip.Addr]bool) bool {
	ipv := make(map[netip.Addr]bool)
	if ip, err := netip.ParseAddr(field(pod.Object, "status", "podIP")); err == nil {
		ipv[ip] = true
	}
	addresses, _, err := unstructured.NestedSlice(pod.Object, "status", "podIPs")
	if err != nil || len(addresses) > 2 {
		return false
	}
	for _, v := range addresses {
		ip, err := netip.ParseAddr(field(object(v), "ip"))
		if err != nil {
			return false
		}
		ipv[ip] = true
	}
	for ip := range expected {
		if !ipv[ip] {
			return false
		}
	}
	return true
}

func (d *Driver) relatedDeploymentReplicas(ctx context.Context, uid string) ([]string, error) {
	items, err := d.client.list(ctx, replicasets, "")
	if err != nil {
		return nil, err
	}
	var children []string
	for i := range items {
		item := &items[i]
		if !references(item, uid) {
			continue
		}
		name, ownerUID, ok := owner(item, deployments)
		child := string(item.GetUID())
		if !ok || ownerUID != uid || name != d.client.name || len(children) >= 128 || slices.Contains(children, child) {
			return nil, errChanged
		}
		children = append(children, child)
	}
	return children, nil
}

// Before launching inference or a worker, establish that the model claim is
// idle even if a remaining Pod has lost the installation labels.
func (d *Driver) dependentsAbsent(ctx context.Context, children []string, deploymentUID string) (bool, error) {
	replicas, err := d.client.list(ctx, replicasets, "")
	if err != nil {
		return false, err
	}
	for i := range replicas {
		obj := &replicas[i]
		if obj.GetLabels()[instanceLabel] == d.workload.Installation ||
			slices.Contains(children, string(obj.GetUID())) || references(obj, deploymentUID) {
			return false, nil
		}
	}
	items, err := d.client.list(ctx, pods, "")
	if err != nil {
		return false, err
	}
	for i := range items {
		obj := &items[i]
		if obj.GetLabels()[instanceLabel] == d.workload.Installation || references(obj, children...) {
			return false, nil
		}
		volumes, _, err := unstructured.NestedSlice(obj.Object, "spec", "volumes")
		if err != nil {
			return false, errChanged
		}
		for _, volume := range volumes {
			if name, found, err := unstructured.NestedString(object(volume), "persistentVolumeClaim", "claimName"); err != nil {
				return false, errChanged
			} else if found && name == d.workload.Storage.Claim {
				return false, nil
			}
		}
	}
	return true, nil
}

func workerStatus(job *unstructured.Unstructured) (string, error) {
	active := count(job.Object, "status", "active")
	succeeded := count(job.Object, "status", "succeeded")
	failed := count(job.Object, "status", "failed")
	conditions, _, err := unstructured.NestedSlice(job.Object, "status", "conditions")
	if err != nil || active < 0 || active > 1 || succeeded < 0 || succeeded > 1 || failed < 0 || len(conditions) > 16 {
		return "", errChanged
	}
	seen := make(map[string]bool)
	kinds := make(map[string]bool)
	for _, cond := range conditions {
		kind, state := field(object(cond), "type"), field(object(cond), "status")
		switch kind {
		case "Complete", "Failed", "Suspended", "FailureTarget", "SuccessCriteriaMet":
		default:
			return "", errChanged
		}
		if seen[kind] || state != "True" && state != "False" && state != "Unknown" {
			return "", errChanged
		}
		seen[kind], kinds[kind] = true, state == "True"
	}
	switch {
	case kinds["Complete"] && !kinds["Failed"] && !kinds["FailureTarget"] && succeeded == 1 && failed == 0 && active == 0:
		return "complete", nil
	case kinds["Failed"] && !kinds["Complete"] && failed > 0 && active == 0:
		return "failed", nil
	case !kinds["Failed"] && !kinds["Complete"] && succeeded == 0:
		return "running", nil
	default:
		return "", errChanged
	}
}
