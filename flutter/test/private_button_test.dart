import 'package:flutter/material.dart';
import 'package:flutter_hbb/common/widgets/private_button.dart';
import 'package:flutter_test/flutter_test.dart';

Widget _host(PrivateActionButton button) => MaterialApp(
      home: Scaffold(
        body: Center(
          child: SizedBox(width: 200, height: 60, child: button),
        ),
      ),
    );

void main() {
  testWidgets('a busy button keeps its icon, turns it and takes no tap',
      (tester) async {
    var taps = 0;
    Widget button(bool busy) => _host(PrivateActionButton(
          label: 'Refresh',
          leading: Icons.refresh_rounded,
          busy: busy,
          onPressed: () => taps++,
        ));

    await tester.pumpWidget(button(true));
    await tester.pump(const Duration(milliseconds: 175));

    // The icon stands in for a spinner, so the label does not move.
    expect(find.byIcon(Icons.refresh_rounded), findsOneWidget);
    expect(find.byType(CircularProgressIndicator), findsNothing);
    double angle() {
      final turn = find
          .ancestor(
            of: find.byIcon(Icons.refresh_rounded),
            matching: find.byType(Transform),
          )
          .first;
      final matrix = tester.widget<Transform>(turn).transform;
      return matrix.entry(1, 0);
    }

    // A quarter into its first turn the icon is on its side.
    expect(angle(), closeTo(1, 0.01));

    await tester.tap(find.text('Refresh'));
    await tester.pump();
    expect(taps, 0);

    // When the action ends the icon finishes its turn instead of jumping.
    await tester.pumpWidget(button(false));
    await tester.pumpAndSettle();
    expect(angle(), closeTo(0, 1e-9));
    expect(taps, 0);

    await tester.tap(find.text('Refresh'));
    await tester.pump();
    expect(taps, 1);
  });

  testWidgets('a button without an action takes no tap', (tester) async {
    await tester.pumpWidget(_host(const PrivateActionButton(
      label: 'Connect',
      filled: true,
      trailing: Icons.arrow_forward_rounded,
    )));
    await tester.pumpAndSettle();

    expect(find.byIcon(Icons.arrow_forward_rounded), findsOneWidget);
    await tester.tap(find.text('Connect'));
    await tester.pump();
    expect(tester.takeException(), isNull);
  });
}
