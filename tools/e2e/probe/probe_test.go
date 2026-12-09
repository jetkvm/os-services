package probe

import (
	"encoding/hex"
	"testing"
)

func TestTheMonitorNameInTheEDIDTellsTheKVMScreenFromAnother(t *testing.T) {
	for _, c := range []struct {
		screen, edid, name string
		kvm                bool
	}{
		// The base block of the EDID that the JetKVM firmware builds for OS
		// Services at 1920x1080.
		{"JetKVM", "00FFFFFFFFFFFF0028B412404D3C2B1A24240103802C187856EE91A3544C99260F505400000001010101010101010101010101010101023A801871382D40582C4500BBF91000001E000000FC004A65744B564D2047756573740A000000FD0017781E8C3C000A202020202020000000FF004A4B564731413242334334440A01C8", "JetKVM Guest", true},
		// The base block of a DELL D2721H.
		{"DELL", "00FFFFFFFFFFFF0010AC132045393639201E0103803C22782ACD25A3574B9F270D5054A54B00714F8180A9C0D1C00101010101010101023A801871382D40582C450056502100001E000000FF00335335475132330A2020202020000000FC0044454C4C204432373231480A20000000FD00384C1E5311000A2020202020200181", "DELL D2721H", false},
		// An output whose EDID property is empty.
		{"no EDID", "", "", false},
	} {
		edid, err := hex.DecodeString(c.edid)
		if err != nil {
			t.Fatal(err)
		}
		name := MonitorName(edid)
		if name != c.name || IsKVMMonitorName(name) != c.kvm {
			t.Errorf("%s: name %q, KVM %t; want %q, %t", c.screen, name, IsKVMMonitorName(name), c.name, c.kvm)
		}
	}
}
