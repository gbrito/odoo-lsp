from .common import ParcelCase


class TestParcel(ParcelCase):
    def test_weight(self):
        self.assertEqual(self.parcel.gross_kg, 5)  # use
        self.assertEqual(self._create_parcel().gross_kg, 0)  # use
        self.assertEqual(self._create_pallet().gross_kg, 0)  # elsewhere
        self.assertEqual(self._unknown().gross_kg, 0)  # possible
