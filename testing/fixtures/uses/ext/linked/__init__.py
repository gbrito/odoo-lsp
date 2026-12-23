from odoo import models


class Parcel(models.Model):
    _inherit = "x.parcel"

    def name_of_carrier(self):
        return self.carrier  # carrier:use
