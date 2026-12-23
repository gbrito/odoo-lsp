from odoo.tests import TransactionCase


class ParcelCase(TransactionCase):
    @classmethod
    def setUpClass(cls):
        super().setUpClass()
        cls.parcel = cls.env["x.parcel"].create({"gross_kg": 5})  # use

    def _create_pallet(self):
        return self.env["x.pallet"].create({})

    def _create_parcel(self, **values):
        parcel = self.env["x.parcel"].create(values)
        return parcel
