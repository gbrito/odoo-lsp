from odoo import models


class Parcel(models.Model):
    _inherit = "x.parcel"

    def heavy(self):
        return self.filtered(lambda parcel: parcel.gross_kg > 30)  # use
