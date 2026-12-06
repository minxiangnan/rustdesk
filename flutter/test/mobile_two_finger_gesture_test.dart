import 'package:flutter/widgets.dart';
import 'package:flutter_hbb/common/widgets/gestures.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  test('two fingers moving together are a drag, with the movement so far', () {
    final tracker = TwoFingerIntentTracker();
    expect(tracker.update(1.0, const Offset(0, 4)), TwoFingerIntent.undecided);
    expect(tracker.update(1.01, const Offset(0, 4)), TwoFingerIntent.undecided);
    expect(tracker.update(1.02, const Offset(0, 4)), TwoFingerIntent.drag);
    expect(tracker.takePending(), const Offset(0, 12));
    expect(tracker.takePending(), Offset.zero);
  });

  test('fingers spreading are a zoom even while they move', () {
    final tracker = TwoFingerIntentTracker();
    expect(tracker.update(1.03, const Offset(0, 6)), TwoFingerIntent.undecided);
    expect(tracker.update(0.93, const Offset(0, 2)), TwoFingerIntent.zoom);
  });

  test('a decided gesture keeps its intent until it ends', () {
    final tracker = TwoFingerIntentTracker();
    tracker.update(1.0, const Offset(20, 0));
    expect(tracker.update(1.5, Offset.zero), TwoFingerIntent.drag);
    tracker.reset();
    expect(tracker.intent, TwoFingerIntent.undecided);
    expect(tracker.update(1.2, Offset.zero), TwoFingerIntent.zoom);
    expect(tracker.update(1.0, const Offset(50, 0)), TwoFingerIntent.zoom);
  });

  test('the cursor goes slower than a slow finger and further than a fast one',
      () {
    expect(mobileCursorGain(0.05), 0.6);
    expect(mobileCursorGain(3.0), 1.8);
    expect(mobileCursorGain(0.5), closeTo(0.94, 0.01));
    var last = 0.0;
    for (var speed = 0.0; speed <= 2.0; speed += 0.1) {
      final gain = mobileCursorGain(speed);
      expect(gain, greaterThanOrEqualTo(last));
      last = gain;
    }
  });
}
